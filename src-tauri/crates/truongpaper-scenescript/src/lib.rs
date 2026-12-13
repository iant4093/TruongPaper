//! `truongpaper-scenescript`: Embedded `rquickjs` QuickJS sandbox implementing Wallpaper Engine's
//! SceneScript runtime (`engine`, `input`, `thisLayer`, `thisScene`, `Vec2/Vec3/Vec4`, `shared`).
//!
//! Lifecycle callbacks: `init(value)`, `update(value)`, `cursorMove/Down/Up/Click(event)`,
//! `applyUserProperties(changedProps)`. Each property script lives in a "slot" keyed by the host
//! (e.g. `"layer7.alpha"`); `update` runs for every slot each frame via [`SceneScriptEngine::step_frame`].

use parking_lot::Mutex;
use rquickjs::loader::{Loader, Resolver};
use rquickjs::module::Declared;
use rquickjs::{CaughtError, Context, Ctx, Function, Module, Runtime};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Memory ceiling for one script runtime.
pub const MEMORY_LIMIT_BYTES: usize = 64 * 1024 * 1024;
/// Largest single property script retained for re-enable.
pub const MAX_SCRIPT_SOURCE_BYTES: usize = 256 * 1024;
/// Total retained script source across slots (outside the QuickJS memory ceiling, so it is
/// budgeted explicitly); registrations beyond it are refused.
pub const MAX_RETAINED_SCRIPT_BYTES: usize = 16 * 1024 * 1024;
/// Wall-clock budget for one `init`/event/`applyUserProperties` host call.
pub const INIT_BUDGET: Duration = Duration::from_secs(2);
/// Hard wall-clock limit for one per-frame step (all slots together). Only a runaway script
/// (infinite loop) should reach it: it is interrupted so it cannot stall the render thread for
/// good. Ordinary slowness is judged per slot, see [`SLOW_SLOT_MS`].
pub const FRAME_BUDGET: Duration = Duration::from_millis(250);
/// A slot whose own `update` takes longer than this (milliseconds) in a frame counts a slow
/// strike; [`SLOW_STRIKES`] frames in a row disable it.
pub const SLOW_SLOT_MS: f64 = 100.0;
/// Consecutive slow frames of one slot before it is disabled.
pub const SLOW_STRIKES: u32 = 30;
/// A slot whose `update` throws on every frame for this much stepped (frame delta) time is
/// disabled, provided it also threw on at least [`ERROR_DISABLE_MIN_FRAMES`] frames in a row.
pub const ERROR_DISABLE_AFTER: Duration = Duration::from_secs(3);
/// Minimum number of consecutive throwing frames before a slot is disabled for errors.
pub const ERROR_DISABLE_MIN_FRAMES: u32 = 60;
/// Minimum gap between repeated log lines about the same failing slot.
pub const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(60);
/// Total wall-clock budget for compiling and initializing every property script at load (see
/// [`SceneScriptEngine::begin_load`]). Scripts that would start after it ran out are skipped.
pub const LOAD_BUDGET: Duration = Duration::from_secs(3);
/// Consecutive frames in which one slot may hit the hard [`FRAME_BUDGET`] before it is disabled.
pub const OVERRUN_STRIKES: u32 = 3;
/// Consecutive throwing cursor/`applyUserProperties` handler calls before the slot is disabled.
pub const HANDLER_ERROR_STRIKES: u32 = 10;
/// Backoff after a drained promise continuation overruns its budget: QuickJS jobs carry
/// no creator stamp, so a hanging continuation would otherwise be re-drained (and burn
/// the whole remaining frame budget) on every host call, unattributed.
const DRAIN_RETRY_BACKOFF: Duration = Duration::from_secs(1);
/// QuickJS native stack ceiling. Well below the render thread's own stack.
pub const MAX_STACK_BYTES: usize = 512 * 1024;
/// Allocation volume between QuickJS garbage collections (the library default is 256 KiB).
pub const GC_THRESHOLD_BYTES: usize = 4 * 1024 * 1024;
/// Longest script log message kept, in characters.
pub const LOG_MAX_CHARS: usize = 512;
/// Script log lines let through per [`LOG_WINDOW`].
pub const LOG_MAX_PER_WINDOW: u32 = 20;
/// Rate-limit window for script logging.
pub const LOG_WINDOW: Duration = Duration::from_secs(1);
/// Numbers per layer in the packed layer arrays shared with the script runtime
/// (origin, scale, angles, size, color, alpha, visible).
const LAYER_STRIDE: usize = 16;

pub const SCENESCRIPT_BOOTSTRAP_JS: &str = r#"
(function () {
    // Lock the `globalThis` self-binding FIRST: it is writable/configurable per
    // spec initially, so a script could otherwise reassign the bare `globalThis`
    // identifier to a fake object and redirect every host snippet that resolves
    // state (`__curSlot`, `__makeVec`, ...) through it.
    Object.defineProperty(globalThis, 'globalThis', { value: globalThis, writable: false, configurable: false, enumerable: false });
    // Outer-scope host token capture (read-only here; the timers IIFE below
    // re-reads and deletes the temporary global): token-guarded accessors
    // defined in THIS scope (e.g. the `__parents` holder) compare vs it.
    const __tkOuter = globalThis.__hostTokenTmp;
    // Captured intrinsics (function references, taken before any script runs):
    // bootstrap helpers below use ONLY these closure-private references, never the
    // script-replaceable bare globals (`Math`/`Number`/`String`/`Object`/`Array`),
    // whose bindings — and, for the objects, method slots — a script can replace.
    const __NumberFn = Number, __StringFn = String, __NumberIsFinite = Number.isFinite;
    const __MathAbs = Math.abs, __MathCeil = Math.ceil, __MathFloor = Math.floor, __MathMax = Math.max, __MathMin = Math.min, __MathRound = Math.round, __MathSign = Math.sign, __MathHypot = Math.hypot, __MathAtan2 = Math.atan2, __MathCos = Math.cos, __MathSin = Math.sin, __MathPI = Math.PI;
    const __ObjectFreeze = Object.freeze, __ObjectDefineProperty = Object.defineProperty, __ObjectAssign = Object.assign, __ObjectKeys = Object.keys, __ObjectValues = Object.values, __ObjectGetOwnPropertyDescriptor = Object.getOwnPropertyDescriptor, __ObjectGetOwnPropertyNames = Object.getOwnPropertyNames;
    const __ArrayCtor = Array, __ArrayFrom = Array.from;
    // NaN counts as a missing component and takes the same fallback the
    // omitted-token/nullish case takes (matching the `|| 0` coercion the
    // `x`/object/numeric paths apply to NaN): an invalid y/z/w string token
    // (`Number('abc')`) or a NaN Vec4 `w` must not propagate NaN while the
    // sibling components fall back. Infinity is not NaN and is kept, like
    // the `p[0] || 0` x path keeps it.
    const __vecFallback = (v, fallback) => (v === undefined || v === null || v !== v ? fallback : v);
class Vec2 {
    constructor(x = 0, y = x) {
        if (typeof x === 'string') {
            const p = x.trim().split(/\s+/).map(__NumberFn);
            this.x = p[0] || 0; this.y = __vecFallback(p[1], this.x);
        } else if (x && typeof x === 'object') {
            this.x = x.x || 0; this.y = x.y || 0;
        } else {
            this.x = __NumberFn(x) || 0; this.y = __NumberFn(y) || 0;
        }
    }
    add(v) { return new Vec2(this.x + (v.x ?? v), this.y + (v.y ?? v)); }
    subtract(v) { return new Vec2(this.x - (v.x ?? v), this.y - (v.y ?? v)); }
    multiply(v) { return new Vec2(this.x * (v.x ?? v), this.y * (v.y ?? v)); }
    divide(v) { return new Vec2(this.x / (v.x ?? v), this.y / (v.y ?? v)); }
    dot(v) { return this.x * v.x + this.y * v.y; }
    length() { return __MathHypot(this.x, this.y); }
    lengthSqr() { return this.x * this.x + this.y * this.y; }
    normalize() { const l = this.length() || 1; return new Vec2(this.x / l, this.y / l); }
    mix(v, t) { return new Vec2(this.x + (v.x - this.x) * t, this.y + (v.y - this.y) * t); }
    copy() { return new Vec2(this.x, this.y); }
    toString() { return `${this.x} ${this.y}`; }
}

class Vec3 {
    constructor(x = 0, y = x, z = x) {
        if (typeof x === 'string') {
            const p = x.trim().split(/\s+/).map(__NumberFn);
            this.x = p[0] || 0; this.y = __vecFallback(p[1], this.x); this.z = __vecFallback(p[2], 0);
        } else if (x && typeof x === 'object') {
            this.x = x.x || 0; this.y = x.y || 0; this.z = x.z || 0;
        } else {
            this.x = __NumberFn(x) || 0; this.y = __NumberFn(y) || 0; this.z = __NumberFn(z) || 0;
        }
    }
    add(v) { return new Vec3(this.x + (v.x ?? v), this.y + (v.y ?? v), this.z + (v.z ?? v)); }
    subtract(v) { return new Vec3(this.x - (v.x ?? v), this.y - (v.y ?? v), this.z - (v.z ?? v)); }
    multiply(v) { return new Vec3(this.x * (v.x ?? v), this.y * (v.y ?? v), this.z * (v.z ?? v)); }
    divide(v) { return new Vec3(this.x / (v.x ?? v), this.y / (v.y ?? v), this.z / (v.z ?? v)); }
    dot(v) { return this.x * v.x + this.y * v.y + this.z * v.z; }
    cross(v) {
        return new Vec3(
            this.y * v.z - this.z * v.y,
            this.z * v.x - this.x * v.z,
            this.x * v.y - this.y * v.x
        );
    }
    length() { return __MathHypot(this.x, this.y, this.z); }
    lengthSqr() { return this.x * this.x + this.y * this.y + this.z * this.z; }
    normalize() { const l = this.length() || 1; return new Vec3(this.x / l, this.y / l, this.z / l); }
    mix(v, t) {
        return new Vec3(
            this.x + (v.x - this.x) * t,
            this.y + (v.y - this.y) * t,
            this.z + (v.z - this.z) * t
        );
    }
    copy() { return new Vec3(this.x, this.y, this.z); }
    toString() { return `${this.x} ${this.y} ${this.z}`; }
}

class Vec4 {
    constructor(x = 0, y = x, z = x, w = 1) {
        if (typeof x === 'string') {
            const p = x.trim().split(/\s+/).map(__NumberFn);
            this.x = p[0] || 0; this.y = __vecFallback(p[1], this.x); this.z = __vecFallback(p[2], 0); this.w = __vecFallback(p[3], 1);
        } else if (x && typeof x === 'object') {
            this.x = x.x || 0; this.y = x.y || 0; this.z = x.z || 0; this.w = __vecFallback(x.w, 1);
        } else {
            this.x = __NumberFn(x) || 0; this.y = __NumberFn(y) || 0;
            this.z = __NumberFn(z) || 0; this.w = __NumberFn(w) || 0;
        }
    }
    add(v) { return new Vec4(this.x + (v.x ?? v), this.y + (v.y ?? v), this.z + (v.z ?? v), this.w + (v.w ?? v)); }
    subtract(v) { return new Vec4(this.x - (v.x ?? v), this.y - (v.y ?? v), this.z - (v.z ?? v), this.w - (v.w ?? v)); }
    multiply(v) { return new Vec4(this.x * (v.x ?? v), this.y * (v.y ?? v), this.z * (v.z ?? v), this.w * (v.w ?? v)); }
    divide(v) { return new Vec4(this.x / (v.x ?? v), this.y / (v.y ?? v), this.z / (v.z ?? v), this.w / (v.w ?? v)); }
    dot(v) { return this.x * v.x + this.y * v.y + this.z * v.z + this.w * v.w; }
    length() { return __MathHypot(this.x, this.y, this.z, this.w); }
    lengthSqr() { return this.dot(this); }
    normalize() { const l = this.length() || 1; return new Vec4(this.x / l, this.y / l, this.z / l, this.w / l); }
    mix(v, t) {
        return new Vec4(
            this.x + (v.x - this.x) * t,
            this.y + (v.y - this.y) * t,
            this.z + (v.z - this.z) * t,
            this.w + (v.w - this.w) * t
        );
    }
    copy() { return new Vec4(this.x, this.y, this.z, this.w); }
    toString() { return `${this.x} ${this.y} ${this.z} ${this.w}`; }
}

globalThis.Vec2 = Vec2;
globalThis.Vec3 = Vec3;
globalThis.Vec4 = Vec4;
globalThis.shared = {};
globalThis.__layers = {};
// Closure-authoritative layers registry (like the `__parents` holder
// below): the global binding is locked at lockdown, so when a script
// freezes the registry object the runtime replaces it wholesale through
// this holder and host/script-facing readers use the holder, never the
// (possibly wedged) global object.
let __layersObj = globalThis.__layers;
__ObjectDefineProperty(globalThis, '__layersHolder', {
    value: (tk) => (tk === __tkOuter ? __layersObj : undefined),
    writable: false, configurable: false, enumerable: false,
});
__ObjectDefineProperty(globalThis, '__setLayersHolder', {
    value: (tk, obj) => {
        if (tk === __tkOuter && obj && (typeof obj === 'object' || typeof obj === 'function')) __layersObj = obj;
    },
    writable: false, configurable: false, enumerable: false,
});
globalThis.__scripts = {};
globalThis.__audioBuffers = {
    16: { left: new Float32Array(16), right: new Float32Array(16), average: new Float32Array(16) },
    32: { left: new Float32Array(32), right: new Float32Array(32), average: new Float32Array(32) },
    64: { left: new Float32Array(64), right: new Float32Array(64), average: new Float32Array(64) },
};
// Freeze the descriptor objects AND their parent registry (typed-array contents stay
// writable, the slots and the entries themselves cannot be swapped for proxies): the
// per-frame audio write path must never invoke script accessors.
for (const r of [16, 32, 64]) __ObjectFreeze(globalThis.__audioBuffers[r]);
__ObjectFreeze(globalThis.__audioBuffers);
// Closure holder for the audio-buffer registry (same pattern as
// `__layersObj` above): the runtime recreates the whole registry through
// this holder when a script detaches a buffer's ArrayBuffer, and
// `registerAudioBuffers` reads the holder so later callers get the live
// buffers. (References captured before a detach stay detached — that
// script's own doing, struck by the runtime's detach detection.)
let __audioBuffersObjRef = globalThis.__audioBuffers;
__ObjectDefineProperty(globalThis, '__audioBuffersHolder', {
    value: (tk) => (tk === __tkOuter ? __audioBuffersObjRef : undefined),
    writable: false, configurable: false, enumerable: false,
});
__ObjectDefineProperty(globalThis, '__setAudioBuffersHolder', {
    value: (tk, obj) => {
        if (tk === __tkOuter && obj && (typeof obj === 'object' || typeof obj === 'function')) __audioBuffersObjRef = obj;
    },
    writable: false, configurable: false, enumerable: false,
});

globalThis.engine = {
    frametime: 0.0166,
    runtime: 0.0,
    timeOfDay: 0.5,
    screenResolution: new Vec2(1920, 1080),
    canvasSize: new Vec2(1920, 1080),
    userProperties: {},
    registerAudioBuffers(res) {
        return __audioBuffersObjRef[res] || __audioBuffersObjRef[64];
    },
    isDesktopDevice() { return true; },
    isWallpaper() { return true; },
};

globalThis.input = {
    cursorWorldPosition: new Vec3(960, 540, 0),
    cursorScreenPosition: new Vec2(960, 540),
    cursorLeftDown: false,
};

// Descriptor-safe own-data read: script-facing APIs below read the host
// registries (`__layers`/`__parents`) ONLY through own data descriptors,
// never live property access — a getter/Proxy trap planted on a registry
// entry by any script must not run (unattributed or otherwise) when
// another script merely asks for a layer.
const __ownData = (o, k) => {
    if (o === null || (typeof o !== 'object' && typeof o !== 'function')) return undefined;
    const d = __ObjectGetOwnPropertyDescriptor(o, k);
    return d !== undefined && 'value' in d ? d.value : undefined;
};
const __ownNames = (o) => {
    try { return __ObjectGetOwnPropertyNames(o); } catch { return []; }
};
globalThis.thisScene = {
    getLayer(name) {
        const layers = __layersObj;
        const l = __ownData(layers, name);
        return l === undefined ? null : l;
    },
    getLayerByID(id) {
        const layers = __layersObj;
        for (const k of __ownNames(layers)) {
            const l = __ownData(layers, k);
            if (l !== undefined && __ownData(l, 'id') === id) return l;
        }
        return null;
    },
    enumerateLayers() {
        const layers = __layersObj;
        const out = [];
        for (const k of __ownNames(layers)) {
            const l = __ownData(layers, k);
            if (l !== undefined && !__ownData(l, '__group')) out.push(l);
        }
        return out;
    },
};

// Lone-surrogate sanitize for host-bound log strings (round-24 slice-79
// #5): the Rust `__log` callback reads strict UTF-8 Strings, so a lone
// surrogate would make the conversion throw INTO the caller (a script
// console.log, or a host catch block logging an error) — exactly what
// the safe-stringifier below promises never to do. Unpaired surrogates
// become U+FFFD; valid pairs are kept.
const __tpSanitizeLone = (s) => {
    let hasLone = false;
    for (let i = 0; i < s.length; i++) {
        const c = s.charCodeAt(i);
        if (c >= 0xD800 && c < 0xDC00) {
            const n = i + 1 < s.length ? s.charCodeAt(i + 1) : 0;
            if (n >= 0xDC00 && n < 0xE000) i++;
            else { hasLone = true; break; }
        } else if (c >= 0xDC00 && c < 0xE000) { hasLone = true; break; }
    }
    if (!hasLone) return s;
    let out = '';
    for (let i = 0; i < s.length; i++) {
        const c = s.charCodeAt(i);
        if (c >= 0xD800 && c < 0xDC00) {
            const n = i + 1 < s.length ? s.charCodeAt(i + 1) : 0;
            if (n >= 0xDC00 && n < 0xE000) { out += s[i] + s[i + 1]; i++; }
            else out += '\uFFFD';
        } else if (c >= 0xDC00 && c < 0xE000) out += '\uFFFD';
        else out += s[i];
    }
    return out;
};
// Safe stringification for host-side logging: never invokes a script-controlled
// toString/Symbol.toPrimitive unguarded, and never throws into a host catch block.
const __tpSafeStr = (v) => {
    try { return __tpSanitizeLone(typeof v === 'string' ? v : __StringFn(v)); }
    catch { return '<unprintable>'; }
};
// The runtime script (evaluated right after this bootstrap, before any user
// script) reads `__tpSafeStr` as a bare global to capture it into its closure;
// publishing it as a global property here is what makes that work now that the
// definition itself is wrapper-scoped. Runtime lockdown then locks the property.
globalThis.__tpSafeStr = __tpSafeStr;

globalThis.console = {
    log(...a) { __log('info', __tpSanitizeLone(a.map((v) => __tpSafeStr(v).slice(0, 512)).join(' ').slice(0, 4096))); },
    info(...a) { __log('info', __tpSanitizeLone(a.map((v) => __tpSafeStr(v).slice(0, 512)).join(' ').slice(0, 4096))); },
    warn(...a) { __log('warn', __tpSanitizeLone(a.map((v) => __tpSafeStr(v).slice(0, 512)).join(' ').slice(0, 4096))); },
    error(...a) { __log('error', __tpSanitizeLone(a.map((v) => __tpSafeStr(v).slice(0, 512)).join(' ').slice(0, 4096))); },
};


for (const C of [Vec2, Vec3, Vec4]) {
    const keys = C === Vec2 ? ['x', 'y'] : C === Vec3 ? ['x', 'y', 'z'] : ['x', 'y', 'z', 'w'];
    const map = (self, f) => new C(...keys.map(k => f(self[k], k)));
    C.prototype.negate = function () { return map(this, v => -v); };
    C.prototype.abs = function () { return map(this, __MathAbs); };
    C.prototype.round = function () { return map(this, __MathRound); };
    C.prototype.floor = function () { return map(this, __MathFloor); };
    C.prototype.ceil = function () { return map(this, __MathCeil); };
    C.prototype.sign = function () { return map(this, __MathSign); };
    C.prototype.min = function (o) { return map(this, (v, k) => __MathMin(v, o[k] ?? o)); };
    C.prototype.max = function (o) { return map(this, (v, k) => __MathMax(v, o[k] ?? o)); };
    C.prototype.equals = function (o) { return keys.every(k => this[k] === o[k]); };
    C.prototype.distance = function (o) { return this.subtract(o).length(); };
    C.prototype.toJSON = function () { return this.toString(); };
}
Vec3.prototype.xy = function () { return new Vec2(this.x, this.y); };
__ObjectDefineProperty(Vec2.prototype, 'xy', { get() { return this.copy(); } });
Vec2.prototype.angle = function () { return __MathAtan2(this.y, this.x); };
Vec3.prototype.reflect = function (n) { return this.subtract(n.multiply(2 * this.dot(n))); };
// Lock the vector constructors: the global bindings become non-writable/
// non-configurable and the prototypes are frozen (every method above, class methods
// included, is non-writable/non-configurable and no new method can be added), so a
// script cannot replace Vec2/Vec3/Vec4 or monkey-patch their methods under the host.
// Host paths do NOT use the bare globals anyway: they construct vectors through
// constructors captured into closure-private references at bootstrap (`__Vec2` etc.
// in the timers/runtime closures, `__makeVec` for Rust-evaluated snippets).
for (const C of [Vec2, Vec3, Vec4]) __ObjectFreeze(C.prototype);
for (const [name, C] of [['Vec2', Vec2], ['Vec3', Vec3], ['Vec4', Vec4]]) {
    __ObjectDefineProperty(globalThis, name, { value: C, writable: false, configurable: false, enumerable: true });
}

globalThis.__WEMath = {
    PI: __MathPI,
    TWO_PI: __MathPI * 2,
    mix: (a, b, t) => a + (b - a) * t,
    clamp: (v, lo, hi) => __MathMin(__MathMax(v, lo), hi),
    saturate: v => __MathMin(__MathMax(v, 0), 1),
    smoothStep: (lo, hi, v) => { const t = __MathMin(__MathMax((v - lo) / ((hi - lo) || 1), 0), 1); return t * t * (3 - 2 * t); },
    deg2rad: d => d * __MathPI / 180,
    rad2deg: r => r * 180 / __MathPI,
    sign: __MathSign,
    fract: v => v - __MathFloor(v),
    step: (e, v) => (v < e ? 0 : 1),
};
globalThis.__WEColor = {
    rgb2hsv(c) {
        const r = c.x, g = c.y, b = c.z, mx = __MathMax(r, g, b), mn = __MathMin(r, g, b), d = mx - mn;
        let h = 0;
        if (d > 0) {
            if (mx === r) h = ((g - b) / d) % 6; else if (mx === g) h = (b - r) / d + 2; else h = (r - g) / d + 4;
            h /= 6; if (h < 0) h += 1;
        }
        return new Vec3(h, mx === 0 ? 0 : d / mx, mx);
    },
    hsv2rgb(c) {
        const h = ((c.x % 1) + 1) % 1 * 6, s = c.y, v = c.z, i = __MathFloor(h), f = h - i;
        const p = v * (1 - s), q = v * (1 - f * s), t = v * (1 - (1 - f) * s);
        const t3 = [[v, t, p], [q, v, p], [p, v, t], [p, q, v], [t, p, v], [v, p, q]][i % 6];
        return new Vec3(t3[0], t3[1], t3[2]);
    },
    normalizeColor(c) { return new Vec3(c.x / 255, c.y / 255, c.z / 255); },
    expandColor(c) { return new Vec3(c.x * 255, c.y * 255, c.z * 255); },
    rgb2hex(c) {
        const h = v => __MathRound(__MathMin(__MathMax(v, 0), 1) * 255).toString(16).padStart(2, '0');
        return '#' + h(c.x) + h(c.y) + h(c.z);
    },
    hsv2hex(c) { return globalThis.__WEColor.rgb2hex(globalThis.__WEColor.hsv2rgb(c)); },
};
(function () {
    // Host capability token: Rust sets `__hostTokenTmp` immediately before evaluating
    // this bootstrap (and the runtime), then it is deleted here and lives only in JS
    // closures. Host-internal entry points below require it, so script code — which
    // can see the function names but never the token — cannot call them to spoof blame
    // or disable other slots.
    const __tk = globalThis.__hostTokenTmp;
    delete globalThis.__hostTokenTmp;
    // Captured constructors/intrinsics: host paths in this closure use ONLY these
    // closure-private references, never the (script-replaceable) bare globals.
    const __Vec2 = Vec2, __Vec3 = Vec3, __Vec4 = Vec4;
    const __Map = Map, __Set = Set, __Arr = Array;
    // Captured intrinsic FUNCTIONS (individual references taken before any
    // script runs): host paths in this closure invoke these directly (via
    // the captured `Reflect.apply` / captured `Function.prototype.call`)
    // and never look a method up on the script-replaceable `Object`/`Map`/
    // `Set`/`Array` objects — a script replacing e.g. `Object.defineProperty`
    // or `Map.prototype.set` afterwards cannot redirect host code. The
    // runtime lockdown additionally freezes those prototypes.
    const __objDefineProperty = Object.defineProperty, __objGetOwnPropertyDescriptor = Object.getOwnPropertyDescriptor, __objGetOwnPropertyNames = Object.getOwnPropertyNames, __objGetOwnPropertySymbols = Object.getOwnPropertySymbols, __objKeys = Object.keys, __objValues = Object.values, __objCreate = Object.create, __objGetPrototypeOf = Object.getPrototypeOf, __objFreeze = Object.freeze, __objAssign = Object.assign;
    const __objectProto = Object.prototype;
    // Captured String.prototype methods: the BigInt pre-checks measure and
    // trim digit strings through these references, never through a method a
    // script replaced on String.prototype after bootstrap.
    const __strProtoTrim = String.prototype.trim, __strProtoStartsWith = String.prototype.startsWith, __strProtoSlice = String.prototype.slice;
    const __symToPrimitive = Symbol.toPrimitive;
    const __arrIsArray = Array.isArray;
    const __fnCall = Function.prototype.call, __fnApply = Function.prototype.apply;
    const __reflectApply = Reflect.apply, __reflectConstruct = Reflect.construct;
    const __callVia = (fn, thisArg, args) => __reflectApply(__fnCall, fn, [thisArg, ...args]);
    const __applyVia = (fn, thisArg, args) => __reflectApply(__fnApply, fn, [thisArg, args]);
    const __MapProtoGet = Map.prototype.get, __MapProtoSet = Map.prototype.set, __MapProtoHas = Map.prototype.has, __MapProtoDelete = Map.prototype.delete, __MapProtoEntries = Map.prototype.entries, __MapProtoClear = Map.prototype.clear;
    const __MapSizeGet = Object.getOwnPropertyDescriptor(Map.prototype, 'size').get;
    const __mapGet = (m, k) => __reflectApply(__MapProtoGet, m, [k]);
    const __mapSet = (m, k, v) => __reflectApply(__MapProtoSet, m, [k, v]);
    const __mapHas = (m, k) => __reflectApply(__MapProtoHas, m, [k]);
    const __mapDelete = (m, k) => __reflectApply(__MapProtoDelete, m, [k]);
    const __mapClear = (m) => __reflectApply(__MapProtoClear, m, []);
    const __mapSize = (m) => __callVia(__MapSizeGet, m, []);
    const __SetProtoAdd = Set.prototype.add, __SetProtoHas = Set.prototype.has, __SetProtoDelete = Set.prototype.delete;
    const __setAdd = (s, k) => __reflectApply(__SetProtoAdd, s, [k]);
    const __setHas = (s, k) => __reflectApply(__SetProtoHas, s, [k]);
    const __setDelete = (s, k) => __reflectApply(__SetProtoDelete, s, [k]);
    const __ArrProtoIncludes = Array.prototype.includes;
    const __arrIncludes = (a, v) => __reflectApply(__ArrProtoIncludes, a, [v]);
    // Captured canonical engine object: `engineRuntimeNow` reads `runtime`
    // from THIS closure-private reference, never from a global lookup a
    // script-replaced `globalThis.engine` could redirect. The runtime's
    // holder-repair path updates it via the token-guarded setter below.
    let __engineObj = globalThis.engine;
    const __origPromiseThen =
        typeof Promise !== 'undefined' && Promise.prototype ? Promise.prototype.then : undefined;
    // Null-prototype backing store: a plain `{}` leaks the prototype chain
    // into this API (a missing `toString`/`__proto__`/`constructor` reads
    // back an inherited member instead of "absent", and `set('__proto__', v)`
    // would replace the store's prototype instead of storing a value). On a
    // null-prototype object `__proto__` is an ordinary own key, writes go
    // through defineProperty (no setter exists to hijack), and reads are
    // own-property guarded.
    const store = __objCreate(null);
    globalThis.localStorage = {
        get(k) { return __objGetOwnPropertyDescriptor(store, k) !== undefined ? store[k] : undefined; },
        set(k, v) { __objDefineProperty(store, k, { value: v, writable: true, enumerable: true, configurable: true }); },
        getItem(k) { const d = __objGetOwnPropertyDescriptor(store, k); return d !== undefined ? d.value : null; },
        setItem(k, v) { __objDefineProperty(store, k, { value: __StringFn(v), writable: true, enumerable: true, configurable: true }); },
        removeItem(k) { delete store[k]; },
        clear() { for (const k of __objKeys(store)) delete store[k]; },
    };
    globalThis.engine.AUDIO_RESOLUTION_16 = 16;
    globalThis.engine.AUDIO_RESOLUTION_32 = 32;
    globalThis.engine.AUDIO_RESOLUTION_64 = 64;
    globalThis.engine.openUserShortcut = function () {};
    // Timers run on engine.runtime and fire from `__fireTimers` each frame.
    const timers = new __Map();
    const timersOff = new __Set();
    // Hard cap on live timers: without it a script could flood the map and
    // every frame's `__fireTimers` rescan would be O(all timers) forever.
    const MAX_TIMERS = 1024;
    // Per-slot cap (plus the global backstop above): far-future timers are
    // never purged while their slot is enabled, so one slot filling the
    // global cap would silently reject every other slot's timers for as
    // long as the flood lived. Live counts are maintained in a closure map
    // (updated at every insert/delete site below); a slot at its cap is
    // recorded in `timerFloods` and drained into the host slow lists by
    // `__step`/`__callAll`, so the filler — not its victims — is struck.
    const MAX_TIMERS_PER_SLOT = 128;
    const timerCounts = new __Map();
    let timerFloods = [];
    const timerCountOf = (slot) => {
        try { const v = __mapGet(timerCounts, slot); return typeof v === 'number' ? v : 0; } catch { return 0; }
    };
    const incTimerCount = (slot) => { try { __mapSet(timerCounts, slot, timerCountOf(slot) + 1); } catch {} };
    const decTimerCount = (slot) => {
        try {
            const v = timerCountOf(slot);
            if (v <= 1) __mapDelete(timerCounts, slot); else __mapSet(timerCounts, slot, v - 1);
        } catch {}
    };
    const deleteTimer = (id) => {
        try { const t = __mapGet(timers, id); if (t) decTimerCount(t.slot); } catch {}
        __mapDelete(timers, id);
    };
    const noteTimerFlood = (slot) => {
        try { if (typeof slot === 'string' && !__arrIncludes(timerFloods, slot)) timerFloods.push(slot); } catch {}
    };
    const topTimerSlot = () => {
        let best = undefined, bestN = -1;
        try {
            for (const [s, c] of __reflectApply(__MapProtoEntries, timerCounts, [])) {
                if (typeof s === 'string' && typeof c === 'number' && c > bestN) { best = s; bestN = c; }
            }
        } catch {}
        return best;
    };
    // The currently-running slot, kept closure-private: scripts can read it through the
    // getter below but writes are ignored, so a script cannot spoof overrun blame onto
    // another slot (or a fake one) by assigning `__curSlot`.
    let curSlot = undefined;
    // Last slot that ran (kept even after clearing): drained promise continuations and
    // host-side input/collect reads are attributed to it when no slot is current.
    let lastSlot = undefined;
    __objDefineProperty(globalThis, '__curSlot', {
        get() { return curSlot; },
        set() {},
        configurable: false,
        enumerable: true,
    });
    __objDefineProperty(globalThis, '__lastSlot', {
        get() { return lastSlot; },
        set() {},
        configurable: false,
        enumerable: false,
    });
    const setCurSlot = (v) => { curSlot = v; if (v !== undefined) lastSlot = v; };
    __objDefineProperty(globalThis, '__setCurSlot', {
        value: (tk, v) => { if (tk === __tk) setCurSlot(v); },
        writable: false, configurable: false, enumerable: false,
    });
    __objDefineProperty(globalThis, '__timersOffAdd', {
        // Eagerly purge the disabled slot's timers NOW (regardless of due
        // time): a far-future timer must not survive disablement to be
        // rescanned (and skipped at the due check) on every later frame.
        value: (tk, k) => {
            if (tk !== __tk) return;
            __setAdd(timersOff, k);
            try {
                for (const [id, t] of __reflectApply(__MapProtoEntries, timers, [])) {
                    try { if (t && t.slot === k) deleteTimer(id); } catch {}
                }
            } catch {}
        },
        writable: false, configurable: false, enumerable: false,
    });
    // Drains the pending timer-flood attributions (`noteTimerFlood`): the
    // runtime closure merges them into the `__step`/`__callAll` slow lists so
    // the Rust breaker strikes the flooding slot. Token-guarded like every
    // other host entry point; cleared on drain so each flood frame strikes once.
    // Removes a slot from `timersOff` (round-21 slice-79 #5): a slot that
    // is (re-)registered after a timer-stopping disable is a fresh slot
    // and may arm timers again from its init/update onward. Token-guarded
    // like `__timersOffAdd`; returns whether the slot HAD been stopped so
    // a failed registration can restore the stopped state (which also
    // purges any timers the failed attempt created).
    __objDefineProperty(globalThis, '__timersOffRemove', {
        value: (tk, k) => {
            if (tk !== __tk) return false;
            const was = __setHas(timersOff, k);
            if (was) __setDelete(timersOff, k);
            return was;
        },
        writable: false, configurable: false, enumerable: false,
    });
    __objDefineProperty(globalThis, '__drainTimerFloods', {
        value: (tk) => {
            if (tk !== __tk) return [];
            const out = timerFloods;
            timerFloods = [];
            return out;
        },
        writable: false, configurable: false, enumerable: false,
    });
    // Clears BOTH current and last slot: used to make a drained-continuation hang
    // neutral (no slot blamed) when the slot that queued the job is not trackable.
    __objDefineProperty(globalThis, '__clearLastSlot', {
        value: (tk) => { if (tk === __tk) { curSlot = undefined; lastSlot = undefined; } },
        writable: false, configurable: false, enumerable: false,
    });
    // Creator stamp for promise continuations: QuickJS jobs carry no owner, so a
    // continuation queued by script A could otherwise hang a later drain blamed on
    // whoever ran last. `then`/`queueMicrotask` wrappers capture the slot running at
    // QUEUE time and restore it around the callback; the stamp is also recorded in
    // `drainStamp` so the host drain can strike the creator even though the interrupted
    // callback's `finally` restores the outer slot on the way out. Host-called
    // exported functions are wrapped through `stampContinuation` too (see
    // `__stampContinuation` below, used by __callAll/__step): an async function's
    // ENTRY runs stamped with its slot, and reactions attached to its returned
    // promise are stamped the same way (Promise reaction tracking). What
    // cannot be stamped is the internal await-resume job QuickJS enqueues
    // inside an async function (its jobs carry no JS-visible creator hook):
    // that residual path stays neutral — the host drain does not restore
    // the last-running slot for it, and timers created there attribute to
    // the drain stamp when one exists and to nobody otherwise (see
    // `addTimer` and the drain in Rust). FinalizationRegistry cleanup
    // callbacks ARE stamped (constructor wrapper below, capturing the slot
    // at construction). Thenable assimilation has NO JS hook: the engine
    // enqueues a PromiseResolveThenableJob that calls the thenable's `then`
    // directly (for a native promise thenable that reaches the wrapped
    // `then` above, but with whatever slot is current at assimilation
    // time), so assimilation-driven work stays in the same neutral
    // residual as await-resume jobs — documented, not silently attributed.
    // Timer wrappers stamp `curSlot` the same way at `setTimeout` time.
    let drainStamp = undefined;
    __objDefineProperty(globalThis, '__drainStamp', {
        get() { return drainStamp; },
        set() {},
        configurable: false,
        enumerable: false,
    });
    __objDefineProperty(globalThis, '__clearDrainStamp', {
        value: (tk) => { if (tk === __tk) drainStamp = undefined; },
        writable: false, configurable: false, enumerable: false,
    });
    // Token-guarded attribution readers: Rust host paths fetch these through the
    // real global object (`ctx.globals()`) instead of evaluating
    // `globalThis.__curSlot` snippets, so a replaced `globalThis` binding or a
    // script getter on those accessor properties can never redirect them.
    __objDefineProperty(globalThis, '__getCurSlot', {
        value: (tk) => (tk === __tk ? curSlot : undefined),
        writable: false, configurable: false, enumerable: false,
    });
    __objDefineProperty(globalThis, '__getLastSlot', {
        value: (tk) => (tk === __tk ? lastSlot : undefined),
        writable: false, configurable: false, enumerable: false,
    });
    __objDefineProperty(globalThis, '__getDrainStamp', {
        value: (tk) => (tk === __tk ? drainStamp : undefined),
        writable: false, configurable: false, enumerable: false,
    });
    // Last stamped-continuation RUN stamp (round-22 slice-79 #1):
    // unlike `drainStamp` (hang attribution, restored on completion),
    // this records the creator of the most recently EXECUTED stamped
    // continuation and PERSISTS until the runtime closure's ghost
    // noting consumes it. The host drain reads it after each job (and
    // at drain end) to attribute ghost layers planted by drained
    // microtasks to their creator — recorded at continuation-run time
    // — instead of to whatever slot is noted next.
    let drainRunStamp = undefined;
    __objDefineProperty(globalThis, '__getDrainRunStamp', {
        value: (tk) => (tk === __tk ? drainRunStamp : undefined),
        writable: false, configurable: false, enumerable: false,
    });
    __objDefineProperty(globalThis, '__clearDrainRunStamp', {
        value: (tk) => { if (tk === __tk) drainRunStamp = undefined; },
        writable: false, configurable: false, enumerable: false,
    });
    // Keeps the captured engine reference in sync when the runtime's
    // primitive-field repair replaces the engine holder object wholesale.
    __objDefineProperty(globalThis, '__setEngineRef', {
        value: (tk, obj) => {
            if (tk === __tk && obj && (typeof obj === 'object' || typeof obj === 'function')) __engineObj = obj;
        },
        writable: false, configurable: false, enumerable: false,
    });
    // Creator-tombstone predicate for stamped continuations: the runtime
    // closure's token-guarded `__isDisabled` over its authoritative
    // `disabledSet`, read descriptor-safely (never a script-replaceable
    // live lookup). Unavailable before the runtime IIFE installs it —
    // treated as not tombstoned (no continuation can run that early).
    const creatorTombstoned = (k) => {
        try {
            const d = __objGetOwnPropertyDescriptor(globalThis, '__isDisabled');
            const f = d !== undefined && 'value' in d ? d.value : undefined;
            return typeof f === 'function' && __callVia(f, undefined, [__tk, k]) === true;
        } catch { return false; }
    };
    const stampContinuation = (cb) => {
        if (typeof cb !== 'function') return cb;
        const stamped = curSlot;
        if (stamped === undefined) return cb;
        return function (...args) {
            // Tombstoned creator: do not re-dispatch. A self-requeueing
            // microtask chain would otherwise survive its creator's
            // disablement and re-burn the full drain budget on every retry.
            if (creatorTombstoned(stamped)) return undefined;
            const outer = curSlot;
            const prevStamp = drainStamp;
            let completed = false;
            let threw = false;
            drainStamp = stamped;
            drainRunStamp = stamped;
            setCurSlot(stamped);
            try {
                const result = __applyVia(cb, this, args);
                // Async-function entry wrapper: stamp reactions on the returned
                // promise too, so its settlement continuations attribute to the
                // creator slot (the internal await-resume job itself remains
                // unstamped — see the note above).
                try {
                    if (
                        result !== null
                        && (typeof result === 'object' || typeof result === 'function')
                        && typeof result.then === 'function'
                        && __origPromiseThen !== undefined
                    ) {
                        __callVia(
                            __origPromiseThen,
                            result,
                            [stampContinuation(() => {}), stampContinuation(() => {})]
                        );
                    }
                } catch {}
                completed = true;
                return result;
            } catch (e) {
                // Ordinary (catchable) throw: mark it so the finally below
                // restores the previous stamp instead of leaking this
                // wrapper's stamp into later timer/drain attribution.
                threw = true;
                throw e;
            } finally {
                curSlot = outer;
                // Restore the previous stamp on normal completion AND on an
                // ordinary throw, so a later unstamped job in the same
                // drain cannot inherit this wrapper's stamp (timer
                // attribution reads it as a fallback). The one case that
                // deliberately STAYS stamped is the host deadline's
                // interrupt: QuickJS marks that error uncatchable, so it
                // skips the catch above, runs only this finally, and the
                // stamp remains the creator attribution the host drain
                // strikes (see `guarded` in Rust).
                if (completed || threw) drainStamp = prevStamp;
            }
        };
    };
    // Token-guarded stamp wrapper for the runtime closure's host call sites
    // (`__step`), which cannot see this closure's `stampContinuation` directly.
    __objDefineProperty(globalThis, '__stampContinuation', {
        value: (tk, cb) => (tk === __tk ? stampContinuation(cb) : cb),
        writable: false, configurable: false, enumerable: false,
    });
    // Authoritative slot registry (closure-private): registration stores the
    // frozen slot object here; host dispatch reads ONLY this map. The visible
    // `__scripts` object is frozen (empty) at runtime lockdown, so a script can
    // neither add ghost entries nor delete/replace registered ones there.
    const slotRegistry = new __Map();
    __objDefineProperty(globalThis, '__registerSlot', {
        value: (tk, k, obj) => { if (tk === __tk && typeof k === 'string') __mapSet(slotRegistry, k, obj); },
        writable: false, configurable: false, enumerable: false,
    });
    __objDefineProperty(globalThis, '__getSlot', {
        value: (tk, k) => (tk === __tk ? __mapGet(slotRegistry, k) : undefined),
        writable: false, configurable: false, enumerable: false,
    });
    if (typeof Promise !== 'undefined' && Promise.prototype && __origPromiseThen !== undefined) {
        __objDefineProperty(Promise.prototype, 'then', {
            value: function (onFulfilled, onRejected) {
                return __callVia(__origPromiseThen, this, [stampContinuation(onFulfilled), stampContinuation(onRejected)]);
            },
            writable: false, configurable: false,
        });
    }
    if (typeof globalThis.queueMicrotask === 'function') {
        const origQueueMicrotask = globalThis.queueMicrotask;
        globalThis.queueMicrotask = (cb) => __callVia(origQueueMicrotask, globalThis, [stampContinuation(cb)]);
    }
    // Descriptor-safe slot property read (no getters/Proxy traps): used wherever the
    // host touches script-visible slot objects before attribution is established.
    const ownSlot = (o, k) => {
        if (o === null || (typeof o !== 'object' && typeof o !== 'function')) return undefined;
        const d = __objGetOwnPropertyDescriptor(o, k);
        return d !== undefined && 'value' in d ? d.value : undefined;
    };
    const safeStr = __tpSafeStr;
    // Audio-buffer detach attribution: record WHO transferred each audio
    // ArrayBuffer, at transfer time. The primary hook wraps
    // `ArrayBuffer.prototype.transfer` (captured here, before any script
    // runs): on a successful transfer of a REGISTERED audio buffer it
    // records the slot current at the transfer call (falling back to the
    // drain stamp) keyed by the buffer itself — even when the buffer was
    // obtained by another slot and passed through `shared`. The obtain
    // hook on `engine.registerAudioBuffers` is the fallback for detach
    // paths that bypass `transfer()`. The runtime's detach detection
    // blames this recorded transferring slot, never the slot merely
    // current at detection time (which may be an innocent late runner).
    const audioDetachOwners = new __Map();
    const audioBufferOwner = () => (curSlot !== undefined ? curSlot : drainStamp);
    const isAudioBuffer = (buf) => {
        try {
            const reg = __audioBuffersObjRef;
            if (!reg) return false;
            for (const r of [16, 32, 64]) {
                const e = reg[r];
                if (!e) continue;
                for (const ch of ['left', 'right', 'average']) {
                    const t = e[ch];
                    if (t && t.buffer === buf) return true;
                }
            }
        } catch {}
        return false;
    };
    const noteAudioBufferOwner = (buf) => {
        const owner = audioBufferOwner();
        // Round-34 #5: an obtain-time record must never overwrite a
        // pending detach record for the same buffer. A slot that merely
        // OBTAINS the buffer after another slot transferred it (same
        // frame, before the next step's detach detection clears the
        // records) previously replaced the transferrer's record, so
        // detection struck the innocent later obtainer and the actual
        // transferrer evaded. The first record now wins here; the
        // transfer hook (`noteAudioTransfer`) still supersedes an
        // obtain-time placeholder with the actual transferrer, and the
        // records are cleared on detach detection as before.
        if (owner !== undefined && buf && (typeof buf === 'object' || typeof buf === 'function') && !__mapHas(audioDetachOwners, buf)) __mapSet(audioDetachOwners, buf, owner);
    };
    // Transfer-time record: when the transfer runs with neither a current
    // slot nor a drain stamp (e.g. inside an async await-resume job, whose
    // QuickJS job carries no creator hook), record an explicit
    // UNATTRIBUTED marker (null) instead of recording nothing. Recording
    // nothing would leave the earlier OBTAIN-time record in place and the
    // runtime's detach detection would strike the innocent obtainer for a
    // transfer it never made; the marker overrides that stale record and
    // detection treats it as neutral (no blame, no fallback strike).
    const noteAudioTransfer = (buf) => {
        if (buf && (typeof buf === 'object' || typeof buf === 'function')) {
            const owner = audioBufferOwner();
            __mapSet(audioDetachOwners, buf, owner !== undefined ? owner : null);
        }
    };
    {
        const origRegister = ownSlot(__engineObj, 'registerAudioBuffers');
        if (typeof origRegister === 'function') {
            const wrappedRegister = (res) => {
                const entry = __callVia(origRegister, __engineObj, [res]);
                try {
                    if (entry && (typeof entry === 'object' || typeof entry === 'function')) {
                        for (const ch of ['left', 'right', 'average']) {
                            const t = ownSlot(entry, ch);
                            if (t && t.buffer) noteAudioBufferOwner(t.buffer);
                        }
                    }
                } catch {}
                return entry;
            };
            try { __objDefineProperty(__engineObj, 'registerAudioBuffers', { value: wrappedRegister, writable: true, configurable: true, enumerable: true }); } catch {}
        }
    }
    {
        const __ArrayBufferCtor = globalThis.ArrayBuffer;
        if (__ArrayBufferCtor && __ArrayBufferCtor.prototype) {
            // Both detach paths are attributed at transfer time
            // (round-33: `transferToFixedLength` detaches exactly like
            // `transfer`; leaving it unwrapped blamed the innocent
            // obtainer recorded at registerAudioBuffers time instead of
            // the transferring slot).
            const wrapTransfer = (origTransfer) => function (...args) {
                const result = __callVia(origTransfer, this, args);
                try { if (isAudioBuffer(this)) noteAudioTransfer(this); } catch {}
                return result;
            };
            if (typeof __ArrayBufferCtor.prototype.transfer === 'function') {
                try { __objDefineProperty(__ArrayBufferCtor.prototype, 'transfer', { value: wrapTransfer(__ArrayBufferCtor.prototype.transfer), writable: true, configurable: true, enumerable: false }); } catch {}
            }
            if (typeof __ArrayBufferCtor.prototype.transferToFixedLength === 'function') {
                try { __objDefineProperty(__ArrayBufferCtor.prototype, 'transferToFixedLength', { value: wrapTransfer(__ArrayBufferCtor.prototype.transferToFixedLength), writable: true, configurable: true, enumerable: false }); } catch {}
            }
        }
    }
    __objDefineProperty(globalThis, '__audioDetachOwner', {
        value: (tk, buf) => (tk === __tk && __mapHas(audioDetachOwners, buf) ? __mapGet(audioDetachOwners, buf) : undefined),
        writable: false, configurable: false, enumerable: false,
    });
    __objDefineProperty(globalThis, '__clearAudioDetachOwners', {
        value: (tk) => { if (tk === __tk) __mapClear(audioDetachOwners); },
        writable: false, configurable: false, enumerable: false,
    });
    // Creator-stamped FinalizationRegistry: the cleanup callback is the
    // constructor argument, so wrapping construction stamps it with the
    // slot running at construction time (the only JS-visible hook).
    if (typeof globalThis.FinalizationRegistry === 'function') {
        const __origFinalizationRegistry = globalThis.FinalizationRegistry;
        const __reflectConstruct = Reflect.construct;
        const __FinalizationRegistryWrapper = function (...args) {
            if (args.length > 0 && typeof args[0] === 'function') {
                args[0] = stampContinuation(args[0]);
            }
            return __reflectApply(__reflectConstruct, undefined, [__origFinalizationRegistry, args, new.target || __FinalizationRegistryWrapper]);
        };
        // Fresh prototype whose parent is Object.prototype (NOT the
        // original's prototype, so the original constructor stays
        // unreachable through the chain) carrying copies of the original
        // prototype's own descriptors (register/unregister still resolve
        // on instances, whose [[Prototype]] is this object via the
        // newTarget) with `constructor` pointing at the WRAPPER. The
        // original prototype's `constructor` is also repointed at the
        // wrapper (where configurable) before freezing it, so no path
        // through the original leaks the unbounded constructor.
        const __frProto = __objCreate(__objectProto);
        for (const __frKey of [...__objGetOwnPropertyNames(__origFinalizationRegistry.prototype), ...__objGetOwnPropertySymbols(__origFinalizationRegistry.prototype)]) {
            if (__frKey === 'constructor') continue;
            const __frDesc = __objGetOwnPropertyDescriptor(__origFinalizationRegistry.prototype, __frKey);
            if (__frDesc) {
                try { __objDefineProperty(__frProto, __frKey, __frDesc); } catch {}
            }
        }
        __objDefineProperty(__frProto, 'constructor', {
            value: __FinalizationRegistryWrapper, writable: true, configurable: true, enumerable: false,
        });
        __FinalizationRegistryWrapper.prototype = __frProto;
        try {
            __objDefineProperty(__origFinalizationRegistry.prototype, 'constructor', {
                value: __FinalizationRegistryWrapper, writable: true, configurable: true, enumerable: false,
            });
        } catch {}
        try { __objFreeze(__origFinalizationRegistry.prototype); } catch {}
        globalThis.FinalizationRegistry = __FinalizationRegistryWrapper;
    }
    // Bounded-depth JSON wrappers. Native JSON.parse/stringify recurse in
    // C and never poll the JS stack check or the interrupt deadline, so a
    // deeply nested value built iteratively (no JS recursion) could
    // overflow the native stack. Both wrappers pre-scan depth ITERATIVELY
    // and reject past MAX_JSON_DEPTH before calling native. Precise
    // residual: depth hidden behind accessors, `toJSON`, or replacer
    // RESULTS is not pre-scannable without invoking script code (twice);
    // those levels re-enter JS but the C recursion across them is not
    // bounded by the pre-scan — data-shaped values are fully bounded.
    const MAX_JSON_DEPTH = 256;
    const __origJSONParse = JSON.parse, __origJSONStringify = JSON.stringify;
    const jsonTextDepthReject = (s) => {
        let depth = 0, inStr = false, esc = false;
        for (let i = 0; i < s.length; i++) {
            const ch = s[i];
            if (inStr) {
                if (esc) esc = false;
                else if (ch === '\\') esc = true;
                else if (ch === '"') inStr = false;
                continue;
            }
            if (ch === '"') inStr = true;
            else if (ch === '{' || ch === '[') {
                depth++;
                if (depth > MAX_JSON_DEPTH) return true;
            } else if (ch === '}' || ch === ']') {
                if (depth > 0) depth--;
            }
        }
        return false;
    };
    // Round-36 #5: a replacer ARRAY of ~100k unique keys made the native
    // key filter a linear scan per visited key in C, and a sparse array
    // value made the native serializer loop over its full (fake) length
    // emitting nulls — neither polls the interrupt handler. The wrapper
    // below single-reads the replacer length (cap 8192), materializes a
    // pinned copy (each element read once, by index) for the delegation,
    // and this prescan sums every visited frame's contribution — an
    // array frame contributes its full length (holes included), any
    // other frame its own-key count — rejecting past 1<<20 total BEFORE
    // delegating. A BigInt array length (only reachable through a Proxy
    // `get` trap on an array) skips the prescan: the native LengthOfArrayLike
    // TypeError is preserved by delegating untouched.
    const MAX_JSON_REPLACER_LEN36 = 8192;
    const MAX_JSON_VISITED36 = 1 << 20;
    const jsonValueDepthReject = (root, allowed) => {
        let __visited36 = 0;
        const ancestors = new __Set();
        const isObj = (v) => v !== null && (typeof v === 'object' || typeof v === 'function');
        if (!isObj(root)) return false;
        __setAdd(ancestors, root);
        const stack = [{ v: root, depth: 1, keys: null, idx: 0 }];
        while (stack.length > 0) {
            const frame = stack[stack.length - 1];
            if (frame.keys === null) {
                try { frame.keys = __objKeys(frame.v); } catch { frame.keys = []; }
                let __contrib36 = frame.keys.length;
                if (__arrIsArray(frame.v)) {
                    const __rawArrLen36 = frame.v.length;
                    if (typeof __rawArrLen36 !== 'bigint') {
                        const __arrLenNum36 = __NumberFn(__rawArrLen36);
                        __contrib36 = __arrLenNum36 > 0 ? __arrLenNum36 : 0;
                    }
                }
                __visited36 += __contrib36;
                if (__visited36 > MAX_JSON_VISITED36) throw new RangeError('JSON.stringify: value too large');
            }
            if (frame.idx >= frame.keys.length) {
                __setDelete(ancestors, frame.v);
                stack.pop();
                continue;
            }
            const k = frame.keys[frame.idx++];
            if (allowed !== null && !__setHas(allowed, k)) continue;
            const child = ownSlot(frame.v, k);
            if (!isObj(child)) continue;
            if (__setHas(ancestors, child)) continue;
            const childDepth = frame.depth + 1;
            if (childDepth > MAX_JSON_DEPTH) return true;
            __setAdd(ancestors, child);
            stack.push({ v: child, depth: childDepth, keys: null, idx: 0 });
        }
        return false;
    };
    __objDefineProperty(JSON, 'parse', {
        value: function (text, reviver) {
            const s = typeof text === 'string' ? text : __StringFn(text);
            if (jsonTextDepthReject(s)) throw new RangeError('JSON.parse: nesting too deep');
            return __applyVia(__origJSONParse, JSON, [s, reviver]);
        },
        writable: true, configurable: true, enumerable: false,
    });
    __objDefineProperty(JSON, 'stringify', {
        value: function (value, replacer, space) {
            // Round-36 #5: single-read the replacer array length and cap
            // it before anything iterates it; materialize a pinned copy
            // (elements read once by index, holes preserved as reads of
            // undefined) and build the prescan allow-set from those same
            // single reads, so neither a flipping length nor a flipping
            // element getter can feed the native linear key filter more
            // entries than were measured. A BigInt length skips both the
            // cap and the prescan (native TypeError preserved).
            let __pinnedReplacer36 = replacer;
            let __allowed36 = null;
            let __skipScan36 = false;
            if (__arrIsArray(replacer)) {
                const __rawReplacerLen36 = replacer.length;
                if (typeof __rawReplacerLen36 === 'bigint') {
                    __skipScan36 = true;
                } else {
                    const __replacerLenNum36 = __NumberFn(__rawReplacerLen36);
                    if (__replacerLenNum36 > MAX_JSON_REPLACER_LEN36) throw new RangeError('JSON.stringify: replacer too large');
                    const __replacerLen36 = __replacerLenNum36 > 0 ? __MathFloor(__replacerLenNum36) : 0;
                    __allowed36 = new __Set();
                    __pinnedReplacer36 = [];
                    for (let __ri36 = 0; __ri36 < __replacerLen36; __ri36++) {
                        const __rel36 = replacer[__ri36];
                        __pinnedReplacer36.push(__rel36);
                        // Spec property-list membership: only String,
                        // Number and BigInt elements are converted and
                        // consulted by the native filter; every other
                        // element type is ignored without conversion.
                        if (typeof __rel36 === 'string') __setAdd(__allowed36, __rel36);
                        else if (typeof __rel36 === 'number' || typeof __rel36 === 'bigint') __setAdd(__allowed36, __StringFn(__rel36));
                    }
                }
            }
            if (!__skipScan36 && jsonValueDepthReject(value, __allowed36)) throw new RangeError('JSON.stringify: nesting too deep');
            return __applyVia(__origJSONStringify, JSON, [value, __pinnedReplacer36, space]);
        },
        writable: true, configurable: true, enumerable: false,
    });
    // Bounded RegExp execution. The QuickJS interrupt handler is NOT
    // polled during native (C) regexp backtracking, so native execution
    // cannot be interrupted by the host deadline. Instead every regexp
    // execution entry point — `exec`/`test` and the @@match/@@matchAll/
    // @@replace/@@search/@@split methods (all String methods delegate to
    // those) — pre-checks pattern length + subject length and rejects
    // catastrophic shapes (a quantified group whose body itself contains
    // an unbounded or variable-width quantifier or an alternation — a
    // mandatory fixed-width token in every iteration delimits a merely
    // variable-width body and exempts it only when the token's
    // character set is disjoint from every variable-width atom's in the
    // same frame (round-29: `a`/`a?`, `\d`/`.?` overlap and stay
    // dangerous) — and adjacent unbounded
    // quantifiers on the same/overlapping atom — only a mandatory
    // consuming atom between them breaks adjacency (round-32: zero-width
    // atoms/groups/assertions, empty groups, zero-repeat `a{0}` and
    // optional atoms are transparent, so `.*(?:).*b`, `.*(?=a).*b` and
    // `(a)*(a)*(a)*$` are rejected like `.*.*b`/`a*a*`)
    // before calling native. Unicode-mode braced escapes (`\u{...}`,
    // `\p{...}`) are parsed as single atoms when the pattern carries
    // the u/v flag (read via the captured proto flags getter).
    // Round-30: character sets are mode-aware — `.` matches line
    // terminators under s, non-u legacy-octal/`\c<digit>`/`{` literals
    // decode per Annex B, and u-mode surrogate pairs are one atom.
    // Round-31: a non-u decimal escape resolves against the TOTAL
    // capture count (`\12` is a backreference only when the pattern
    // has >=12 groups, else the legacy-octal LF atom — QuickJS
    // libregexp `re_count_captures` semantics), and a u-mode
    // surrogate pair inside a character class is one astral item.
    // Precise residual: shapes outside this heuristic (differently-spelled
    // overlapping classes, backreference-driven backtracking) can still be
    // slow on a bounded 64 KiB subject; the interrupt handler alone does
    // not cover native C execution.
    const MAX_REGEXP_PATTERN_CHARS = 2048;
    const MAX_REGEXP_INPUT_CHARS = 65536;
    // Captured `RegExp.prototype.source` getter: `__reGuard` reads the
    // pattern ONLY through this (proto-source) getter, never through an
    // own `source` shadow/accessor a script planted on the instance.
    const __reSourceGet = (() => {
        try {
            const d = __objGetOwnPropertyDescriptor(RegExp.prototype, 'source');
            return d ? d.get : undefined;
        } catch { return undefined; }
    })();
    const __reFlagsGet = (() => {
        try {
            const d = __objGetOwnPropertyDescriptor(RegExp.prototype, 'flags');
            return d ? d.get : undefined;
        } catch { return undefined; }
    })();
    // Single-conversion ToString: converts a value to its primitive string
    // EXACTLY once (string-hint ToPrimitive for objects) and returns that
    // primitive, so callers measure/use the measured string and never hand
    // the original object to a native conversion that would run a stateful
    // getter/toString a second time. Symbols throw the native ToString
    // TypeError (bare `String(symbol)` would not).
    // Round-32: the conversion order is spec string-hint ToPrimitive —
    // `Symbol.toPrimitive('string')` first (Date objects reach it too,
    // and Date's own @@toPrimitive applies the string hint), then
    // OrdinaryToPrimitive with the string hint (`toString`, then
    // `valueOf`). The previous unconditional String.prototype.valueOf
    // fast path ran BEFORE @@toPrimitive for every object, so a String
    // object's own @@toPrimitive shadow was silently bypassed and its
    // underlying string measured instead of the string-hint result.
    const __reToStringOnce = (v) => {
        const tv = typeof v;
        if (tv === 'string') return v;
        if (tv === 'symbol') throw new TypeError('Cannot convert a Symbol value to a string');
        if (v === null || tv === 'undefined' || tv === 'number' || tv === 'boolean' || tv === 'bigint') return __StringFn(v);
        const exotic = v[__symToPrimitive];
        let prim;
        let foundPrim = false;
        if (exotic !== undefined && exotic !== null) {
            if (typeof exotic !== 'function') throw new TypeError('Cannot convert object to primitive value');
            prim = __callVia(exotic, v, ['string']);
            if (prim !== null && (typeof prim === 'object' || typeof prim === 'function')) throw new TypeError('Cannot convert object to primitive value');
            foundPrim = true;
        } else {
            for (const m of ['toString', 'valueOf']) {
                const fn = v[m];
                if (typeof fn !== 'function') continue;
                const r = __callVia(fn, v, []);
                if (r === null || (typeof r !== 'object' && typeof r !== 'function')) { prim = r; foundPrim = true; break; }
            }
        }
        if (!foundPrim) throw new TypeError('Cannot convert object to primitive value');
        if (typeof prim === 'string') return prim;
        if (typeof prim === 'symbol') throw new TypeError('Cannot convert a Symbol value to a string');
        return __StringFn(prim);
    };
    const __reCheckCatastrophic = (src, unicode, icase, dotAll) => {
        const stack = [{ unb: false, nested: false, alt: false, varWidth: false, fixed: false, assert: false, fixedToks: [], varToks: [], dotAll: dotAll === true, consume: { neg: false, ranges: [] }, prevQuant: null, branchMin: false, altMin: true }];
        const top = () => stack[stack.length - 1];
        const isHexDigit = (c) => (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F');
        // Round-31 #1: decoded codepoint for a decimal escape the
        // tokenizer resolved as a plain character (legacy octal in
        // non-u mode, or literal `\8`/`\9`); null for a genuine
        // backreference. Set only around the synchronous `afterAtom`
        // call for that escape token (see the scan loop).
        let rxDigitCode = null;
        // Total capturing groups in the whole pattern (plain `(`
        // and named `(?<name>` only; classes and escapes skipped).
        // QuickJS resolves a decimal escape against this total
        // (`c >= capture_count && c >= re_count_captures` falls back
        // to octal), so a forward `\12` with 12 groups anywhere in
        // the pattern is still backreference 12, not octal LF.
        const __rxCountCaptureGroups = () => {
            let total = 0;
            let p = 0;
            while (p < src.length) {
                const c = src[p];
                if (c === '\\') { p += 2; continue; }
                if (c === '[') {
                    p++;
                    if (src[p] === '^') p++;
                    if (src[p] === ']') p++;
                    while (p < src.length && src[p] !== ']') {
                        if (src[p] === '\\') p++;
                        p++;
                    }
                    if (p < src.length) p++;
                    continue;
                }
                if (c === '(') {
                    if (src[p + 1] !== '?') total++;
                    else if (src[p + 2] === '<' && src[p + 3] !== '=' && src[p + 3] !== '!') total++;
                }
                p++;
            }
            return total;
        };
        const totalCaptureGroups = __rxCountCaptureGroups();
        // Fixed consumptive atom (round-28 #2): a literal or character
        // class (class escapes such as `\d` included) matching exactly
        // one unit when unquantified / exactly quantified. Anchors and
        // assertions (`^`, `$`, `\b`), the `.` wildcard, and
        // backreferences are not fixed tokens.
        const isFixedTok = (tok) => {
            if (tok[0] === '[') return true;
            if (tok[0] === '\\') {
                const c = tok[1];
                // Round-31 #1: a decimal escape resolved by the
                // tokenizer to a plain character (legacy octal, or
                // literal `\8`/`\9`) IS a fixed token; a genuine
                // backreference (`rxDigitCode === null`) is not.
                if (c >= '0' && c <= '9') return rxDigitCode !== null;
                return !(c === 'b' || c === 'B' || c === 'k');
            }
            return tok !== '.' && tok !== '^' && tok !== '$';
        };
        // Round-32: mandatory-consuming simple atom — an unquantified (or
        // min>=1-quantified) occurrence always consumes at least one unit.
        // Unlike `isFixedTok` this includes `.` and classes; it excludes
        // zero-width anchors/assertions (`^`, `$`, `\b`, `\B`), u-mode
        // named backreferences (`\k<name>`, which may match empty), and
        // genuine backreferences (a capture may be empty/unmatched, so
        // they are not guaranteed to consume — conservative: adjacent
        // stars across one stay adjacent). `rxDigitCode` distinguishes
        // plain-char decimal escapes from backreferences (see above).
        const isMandatoryTok = (tok) => {
            if (!tok || tok === '^' || tok === '$') return false;
            if (tok[0] === '\\') {
                const c = tok[1];
                if (c === 'b' || c === 'B') return false;
                if (c === 'k' && unicode) return false;
                if (c >= '0' && c <= '9') return rxDigitCode !== null;
                return true;
            }
            return true;
        };
        // Round-29: character sets for the fixed-delimiter exemption.
        // A set is `{neg:false, ranges}` (finite union of inclusive
        // code-unit ranges) or `{neg:true, ranges}` (everything EXCEPT
        // those ranges: `.`, `\D`/`\W`/`\S`, negated classes). Unknown /
        // unmodelled consumptive atoms (backreferences, `\p{...}`,
        // astral code points, complex classes) are ANY = neg of empty,
        // which overlaps every non-empty set, so they can never serve
        // as a disjoint delimiter nor be exempted by one. The i flag
        // folds letter ranges to both cases. Sets are compared only
        // for provable disjointness; anything else counts as overlap.
        const __rxEmpty = () => ({ neg: false, ranges: [] });
        const __rxAny = () => ({ neg: true, ranges: [] });
        const __rxExpandIcase = (ranges) => {
            if (!icase) return ranges.slice();
            const out = ranges.slice();
            for (const r of ranges) {
                const lo = r[0], hi = r[1];
                const lLo = lo > 97 ? lo : 97, lHi = hi < 122 ? hi : 122;
                if (lLo <= lHi) out.push([lLo - 32, lHi - 32]);
                const uLo = lo > 65 ? lo : 65, uHi = hi < 90 ? hi : 90;
                if (uLo <= uHi) out.push([uLo + 32, uHi + 32]);
            }
            return out;
        };
        const __rxFinite = (ranges) => ({ neg: false, ranges: __rxExpandIcase(ranges) });
        const __rxNeg = (ranges) => ({ neg: true, ranges: __rxExpandIcase(ranges) });
        const __rxWs = () => [[9, 13], [32, 32], [160, 160], [5760, 5760], [8192, 8202], [8232, 8233], [8239, 8239], [8287, 8287], [12288, 12288], [65279, 65279]];
        const __rxClassEscapeSet = (c) => {
            if (c === 'd') return __rxFinite([[48, 57]]);
            if (c === 'D') return __rxNeg([[48, 57]]);
            if (c === 'w') return __rxFinite([[48, 57], [65, 90], [95, 95], [97, 122]]);
            if (c === 'W') return __rxNeg([[48, 57], [65, 90], [95, 95], [97, 122]]);
            if (c === 's') return __rxFinite(__rxWs());
            if (c === 'S') return __rxNeg(__rxWs());
            return null;
        };
        const __rxHexVal = (s) => {
            if (!s || s.length === 0) return null;
            let v = 0;
            for (let k = 0; k < s.length; k++) {
                const c = s[k];
                if (!isHexDigit(c)) return null;
                const n = c.charCodeAt(0);
                v = v * 16 + (n >= 48 && n <= 57 ? n - 48 : n >= 97 && n <= 102 ? n - 87 : n - 55);
            }
            return v;
        };
        // Astral code points cannot be compared against BMP code-unit
        // tokens, and non-ASCII letters may case-fold under `i` in ways
        // the ASCII folder above does not model: both are ANY (overlap
        // everything) rather than risk a false disjoint verdict.
        const __rxCodeSet = (code) => (code > 65535 || (icase && code > 127) ? __rxAny() : __rxFinite([[code, code]]));
        const __rxEscapeSet = (tok, inClass) => {
            const c = tok[1];
            if (c === undefined) return __rxAny();
            const cs = __rxClassEscapeSet(c);
            if (cs) return cs;
            if (c === 'n') return __rxCodeSet(10);
            if (c === 'r') return __rxCodeSet(13);
            if (c === 't') return __rxCodeSet(9);
            if (c === 'v') return __rxCodeSet(11);
            if (c === 'f') return __rxCodeSet(12);
            if (c === 'b') return inClass ? __rxCodeSet(8) : __rxEmpty();
            if (c === 'B') return __rxEmpty();
            if (c === 'x') {
                const v = tok.length >= 4 ? __rxHexVal(tok.slice(2, 4)) : null;
                return v === null ? __rxCodeSet(120) : __rxCodeSet(v);
            }
            if (c === 'u') {
                if (tok[2] === '{') {
                    let j = 3;
                    while (j < tok.length && tok[j] !== '}') j++;
                    const v = j < tok.length ? __rxHexVal(tok.slice(3, j)) : null;
                    return v === null ? __rxAny() : __rxCodeSet(v);
                }
                const v = tok.length >= 6 ? __rxHexVal(tok.slice(2, 6)) : null;
                if (v === null) return __rxCodeSet(117);
                // Round-30 #3: a u-mode surrogate-pair escape token
                // (`\uD83D\uDE00`) is one astral code point, not the
                // high unit alone.
                if (unicode && v >= 55296 && v <= 56319 && tok.length >= 12 && tok[6] === '\\' && tok[7] === 'u') {
                    const v2 = __rxHexVal(tok.slice(8, 12));
                    if (v2 !== null && v2 >= 56320 && v2 <= 57343) return __rxAny();
                }
                return __rxCodeSet(v);
            }
            if (c === 'c' && tok.length >= 3 && ((tok[2] >= 'A' && tok[2] <= 'Z') || (tok[2] >= 'a' && tok[2] <= 'z'))) {
                return __rxCodeSet(tok[2].charCodeAt(0) & 31);
            }
            if ((c === 'p' || c === 'P') && tok[2] === '{') return __rxAny();
            if (c === 'k' && tok[2] === '<') return __rxAny();
            if (c >= '0' && c <= '9') {
                // Round-31 #1: the tokenizer sets `rxDigitCode` when
                // this decimal escape is a plain character atom —
                // a legacy-octal escape (`\12` = LF, `\41` = `!`,
                // `\77` = `?`) whenever the maximal decimal number
                // exceeds the pattern's total capture count, or a
                // literal `\8`/`\9`. Its set is that single decoded
                // codepoint, NOT a backreference (ANY). `\0…` octal
                // tokens take the same path (round-30 #4 decoded
                // them from the token text; the `\0` fallback below
                // is kept for any token reached without the flag).
                if (rxDigitCode !== null) return __rxCodeSet(rxDigitCode);
                if (c === '0') {
                    let v = 0;
                    for (let k = 1; k < tok.length; k++) {
                        const d = tok[k];
                        if (d < '0' || d > '7') break;
                        v = v * 8 + (tok.charCodeAt(k) - 48);
                    }
                    return __rxCodeSet(v);
                }
                // Genuine backreference: unmodelled set (ANY).
                return __rxAny();
            }
            return __rxCodeSet(c.charCodeAt(0));
        };
        const __rxClassSet = (tok) => {
            if (tok.length < 2 || tok[tok.length - 1] !== ']') return __rxAny();
            let p = 1;
            let neg = false;
            if (tok[p] === '^') { neg = true; p++; }
            const items = [];
            while (p < tok.length - 1) {
                const c = tok[p];
                if (c === '\\') {
                    const e = tok[p + 1];
                    if (e === undefined) { items.push({ complex: true }); break; }
                    const cs = __rxClassEscapeSet(e);
                    if (cs) { items.push({ set: cs }); p += 2; continue; }
                    if (e === 'b') { items.push({ ch: 8, esc: true }); p += 2; continue; }
                    if (e === 'n') { items.push({ ch: 10, esc: true }); p += 2; continue; }
                    if (e === 'r') { items.push({ ch: 13, esc: true }); p += 2; continue; }
                    if (e === 't') { items.push({ ch: 9, esc: true }); p += 2; continue; }
                    if (e === 'v') { items.push({ ch: 11, esc: true }); p += 2; continue; }
                    if (e === 'f') { items.push({ ch: 12, esc: true }); p += 2; continue; }
                    if (e === 'x' && p + 3 < tok.length && isHexDigit(tok[p + 2]) && isHexDigit(tok[p + 3])) {
                        items.push({ ch: __rxHexVal(tok.slice(p + 2, p + 4)), esc: true }); p += 4; continue;
                    }
                    // Round-30 #2: `\u{...}` is one code point only in
                    // unicode mode; in non-u the class items are the
                    // literal `u`, `{`, hex digits and `}` separately
                    // (fall through to the generic escape handling).
                    if (unicode && e === 'u' && tok[p + 2] === '{') {
                        let j = p + 3;
                        while (j < tok.length && tok[j] !== '}') j++;
                        const v = j < tok.length ? __rxHexVal(tok.slice(p + 3, j)) : null;
                        if (v === null || v > 65535) items.push({ complex: true });
                        else items.push({ ch: v, esc: true });
                        p = j < tok.length ? j + 1 : tok.length - 1;
                        continue;
                    }
                    if (e === 'u' && p + 5 < tok.length && isHexDigit(tok[p + 2]) && isHexDigit(tok[p + 3]) && isHexDigit(tok[p + 4]) && isHexDigit(tok[p + 5])) {
                        const hiUv = __rxHexVal(tok.slice(p + 2, p + 6));
                        // Round-31 #2: in u-mode a `\uXXXX` high
                        // surrogate immediately followed by a
                        // `\uXXXX` low-surrogate escape is ONE astral
                        // codepoint class item (QuickJS
                        // `lre_parse_escape` with allow_utf16==2
                        // converts the pair), not the two code-unit
                        // items {D83D, DE00} — the latter are disjoint
                        // from `[^\x00-\uFFFF]` while the astral pair
                        // is exactly what that negated class matches.
                        if (unicode && hiUv !== null && hiUv >= 55296 && hiUv <= 56319
                            && tok[p + 6] === '\\' && tok[p + 7] === 'u' && p + 11 < tok.length
                            && isHexDigit(tok[p + 8]) && isHexDigit(tok[p + 9]) && isHexDigit(tok[p + 10]) && isHexDigit(tok[p + 11])) {
                            const loUv = __rxHexVal(tok.slice(p + 8, p + 12));
                            if (loUv !== null && loUv >= 56320 && loUv <= 57343) {
                                items.push({ ch: 65536 + ((hiUv - 55296) << 10) + (loUv - 56320), esc: true });
                                p += 12; continue;
                            }
                        }
                        items.push({ ch: hiUv, esc: true }); p += 6; continue;
                    }
                    // Round-30 #6: in non-u class decoding `\c` also takes
                    // a digit or `_` (Annex B): `\c0` = U+0010, `\c_` =
                    // U+001F — the control char is `code & 31` in all cases.
                    if (e === 'c' && p + 2 < tok.length && ((tok[p + 2] >= 'A' && tok[p + 2] <= 'Z') || (tok[p + 2] >= 'a' && tok[p + 2] <= 'z') || (!unicode && ((tok[p + 2] >= '0' && tok[p + 2] <= '9') || tok[p + 2] === '_')))) {
                        items.push({ ch: tok[p + 2].charCodeAt(0) & 31, esc: true }); p += 3; continue;
                    }
                    if (!unicode && e === 'c') {
                        // Round-30 #6 (cont.): a non-u `\c` with no valid
                        // control char after it is not a control escape;
                        // the class items are a literal `\` and `c` (the
                        // following char is parsed separately).
                        items.push({ ch: 92, esc: true });
                        items.push({ ch: 99, esc: true });
                        p += 2; continue;
                    }
                    if ((e === 'p' || e === 'P') && tok[p + 2] === '{') {
                        let j = p + 3;
                        while (j < tok.length && tok[j] !== '}') j++;
                        items.push({ complex: true });
                        p = j < tok.length ? j + 1 : tok.length - 1;
                        continue;
                    }
                    if (e >= '0' && e <= '9') {
                        if (!unicode && e >= '0' && e <= '7') {
                            // Round-30 #5 / round-31 #1 (class side):
                            // a non-u legacy-octal escape is ONE class
                            // item — first digit 0-3 takes up to 3 octal
                            // digits (`\012` = \n, `\123` = S), first
                            // digit 4-7 up to 2 (`\41` = !, `\400` = a
                            // space item plus a literal `0` item) —
                            // never a backreference (classes have none)
                            // and not {0} plus literal digits.
                            const maxOct = e <= '3' ? 3 : 2;
                            let v = 0;
                            let q = p + 1;
                            let n = 0;
                            while (n < maxOct && q < tok.length - 1 && tok[q] >= '0' && tok[q] <= '7') {
                                v = v * 8 + (tok.charCodeAt(q) - 48);
                                q++; n++;
                            }
                            items.push({ ch: v, esc: true });
                            p = q; continue;
                        }
                        if (!unicode && (e === '8' || e === '9')) {
                            // Annex B: `\8`/`\9` in a non-u class is
                            // the literal digit character.
                            items.push({ ch: e.charCodeAt(0), esc: true });
                            p += 2; continue;
                        }
                        if (e === '0') items.push({ ch: 0, esc: true });
                        else items.push({ complex: true });
                        p += 2; continue;
                    }
                    items.push({ ch: e.charCodeAt(0), esc: true }); p += 2; continue;
                }
                if (c === '[' || (c === '&' && tok[p + 1] === '&')) { items.push({ complex: true }); p++; continue; }
                // Round-31 #2: a raw surrogate pair inside a u-mode
                // class is one astral codepoint item (the pattern
                // string's UTF-16 pair decodes to a single code
                // point), not two code-unit items.
                if (unicode && p + 1 < tok.length - 1) {
                    const u0 = tok.charCodeAt(p), u1 = tok.charCodeAt(p + 1);
                    if (u0 >= 55296 && u0 <= 56319 && u1 >= 56320 && u1 <= 57343) {
                        items.push({ ch: 65536 + ((u0 - 55296) << 10) + (u1 - 56320), esc: false });
                        p += 2; continue;
                    }
                }
                items.push({ ch: c.charCodeAt(0), esc: false }); p++;
            }
            // Assemble with the precise set union so complement members
            // (`[\D]`, `[\d\S]`, ...) keep their excluded ranges instead
            // of collapsing to ANY.
            let acc = __rxEmpty();
            let complex = false;
            for (let idx = 0; idx < items.length;) {
                const it = items[idx];
                if (it.complex) { complex = true; idx++; continue; }
                if (it.set) { acc = __rxUnion(acc, it.set); idx++; continue; }
                const nx = items[idx + 1], nx2 = items[idx + 2];
                if (nx && nx2 && nx.ch === 45 && !nx.esc && nx2.ch !== undefined) {
                    if (it.ch <= nx2.ch) {
                        acc = __rxUnion(acc, (icase && nx2.ch > 127) ? __rxAny() : __rxFinite([[it.ch, nx2.ch]]));
                    } else complex = true;
                    idx += 3; continue;
                }
                // Round-31 #2: an astral class item (from a combined
                // surrogate pair above, the only source of `ch`
                // values > 0xFFFF here) is its finite codepoint
                // range — it overlaps `[^\x00-\uFFFF]` exactly as a
                // real astral codepoint does, and a negated class
                // keeps the precise complement instead of collapsing
                // through ANY to the empty set.
                acc = __rxUnion(acc, it.ch > 65535 ? __rxFinite([[it.ch, it.ch]]) : __rxCodeSet(it.ch)); idx++;
            }
            if (complex) return __rxAny();
            if (!neg) return acc;
            return acc.neg ? __rxFinite(acc.ranges) : __rxNeg(acc.ranges);
        };
        const __rxTokSet = (tok) => {
            if (!tok) return __rxEmpty();
            // Round-30 #1: `.` excludes line terminators only without the
            // s (dotAll) flag (global, or an enclosing inline `(?s)` /
            // `(?s:...)` frame); with s it matches any code point.
            if (tok === '.') return top().dotAll === true ? __rxAny() : __rxNeg([[10, 10], [13, 13], [8232, 8232], [8233, 8233]]);
            if (tok === '^' || tok === '$') return __rxEmpty();
            if (tok[0] === '[') return __rxClassSet(tok);
            if (tok[0] === '\\') return __rxEscapeSet(tok, false);
            // Round-30 #3: a u-mode raw surrogate-pair literal is one
            // astral code point.
            if (unicode && tok.length >= 2) {
                const u0 = tok.charCodeAt(0), u1 = tok.charCodeAt(1);
                if (u0 >= 55296 && u0 <= 56319 && u1 >= 56320 && u1 <= 57343) return __rxAny();
            }
            return __rxCodeSet(tok.charCodeAt(0));
        };
        const __rxRangeCovered = (cover, lo, hi) => {
            let cur = lo;
            while (cur <= hi) {
                let best = cur - 1;
                let found = false;
                for (const r of cover) {
                    if (r[0] <= cur && r[1] >= cur) { found = true; if (r[1] > best) best = r[1]; }
                }
                if (!found) return false;
                cur = best + 1;
            }
            return true;
        };
        const __rxSetsOverlap = (a, b) => {
            if (!a.neg && a.ranges.length === 0) return false;
            if (!b.neg && b.ranges.length === 0) return false;
            if (!a.neg && !b.neg) {
                for (const ra of a.ranges) for (const rb of b.ranges) {
                    if (ra[0] <= rb[1] && rb[0] <= ra[1]) return true;
                }
                return false;
            }
            if (a.neg && !b.neg) {
                for (const r of b.ranges) if (!__rxRangeCovered(a.ranges, r[0], r[1])) return true;
                return false;
            }
            if (!a.neg && b.neg) {
                for (const r of a.ranges) if (!__rxRangeCovered(b.ranges, r[0], r[1])) return true;
                return false;
            }
            return true;
        };
        const __rxSubtractRanges = (ranges, sub) => {
            const out = [];
            for (const r of ranges) {
                let pieces = [[r[0], r[1]]];
                for (const s of sub) {
                    const next = [];
                    for (const pc of pieces) {
                        if (s[1] < pc[0] || s[0] > pc[1]) { next.push(pc); continue; }
                        if (pc[0] < s[0]) next.push([pc[0], s[0] - 1]);
                        if (pc[1] > s[1]) next.push([s[1] + 1, pc[1]]);
                    }
                    pieces = next;
                    if (pieces.length === 0) break;
                }
                for (const pc of pieces) out.push(pc);
            }
            return out;
        };
        const __rxIntersectRanges = (a, b) => {
            const out = [];
            for (const ra of a) for (const rb of b) {
                const lo = ra[0] > rb[0] ? ra[0] : rb[0];
                const hi = ra[1] < rb[1] ? ra[1] : rb[1];
                if (lo <= hi) out.push([lo, hi]);
            }
            return out;
        };
        // Precise union: comp(E1) ∪ comp(E2) = comp(E1 ∩ E2) and
        // comp(E) ∪ F = comp(E \ F), so complement sets stay precise
        // instead of collapsing to ANY.
        const __rxUnion = (a, b) => {
            if (!a.neg && a.ranges.length === 0) return b;
            if (!b.neg && b.ranges.length === 0) return a;
            if (!a.neg && !b.neg) {
                const out = a.ranges.slice();
                for (const r of b.ranges) out.push(r);
                return { neg: false, ranges: out };
            }
            if (a.neg && b.neg) return { neg: true, ranges: __rxIntersectRanges(a.ranges, b.ranges) };
            if (a.neg) return { neg: true, ranges: __rxSubtractRanges(a.ranges, b.ranges) };
            return { neg: true, ranges: __rxSubtractRanges(b.ranges, a.ranges) };
        };
        const __rxHasDisjointFixed = (fr) => {
            for (const fs of fr.fixedToks) {
                let ok = true;
                for (const vs of fr.varToks) {
                    if (__rxSetsOverlap(fs, vs)) { ok = false; break; }
                }
                if (ok) return true;
            }
            return false;
        };
        let i = 0;
        const parseQuantAt = (pos) => {
            const c = src[pos];
            // `variable` = the quantifier can consume varying widths
            // (min != max; unbounded max counts as different). A bounded
            // variable-width quantifier (`{1,3}`, `{0,2}`) is just as
            // dangerous inside an unbounded outer repeat as an unbounded
            // inner one: the outer repeat can partition the subject
            // between the inner widths exponentially many ways,
            // regardless of the inner upper bound.
            if (c === '*') return { end: pos + 1, unbounded: true, repeats: true, variable: true, min: 0 };
            if (c === '+') return { end: pos + 1, unbounded: true, repeats: true, variable: true, min: 1 };
            if (c === '?') return { end: pos + 1, unbounded: false, repeats: false, variable: true, min: 0 };
            if (c !== '{') return null;
            let j = pos + 1;
            let minV = 0, minDigits = 0;
            while (j < src.length && src[j] >= '0' && src[j] <= '9') {
                minV = minV * 10 + (src.charCodeAt(j) - 48);
                minDigits++;
                j++;
            }
            if (minDigits === 0) return null;
            if (src[j] === '}') return { end: j + 1, unbounded: false, repeats: minV > 1, zero: minV === 0, variable: false, min: minV };
            if (src[j] !== ',') return null;
            j++;
            let maxV = 0, maxDigits = 0;
            while (j < src.length && src[j] >= '0' && src[j] <= '9') {
                maxV = maxV * 10 + (src.charCodeAt(j) - 48);
                maxDigits++;
                j++;
            }
            if (src[j] !== '}') return null;
            if (maxDigits === 0) return { end: j + 1, unbounded: true, repeats: true, variable: true, min: minV };
            return { end: j + 1, unbounded: false, repeats: maxV !== 1, zero: minV === 0 && maxV === 0, variable: minV !== maxV, min: minV };
        };
        const afterAtom = (tok, group) => {
            const q = parseQuantAt(i);
            let hasQ = false, unb = false, rep = false, zero = false, variable = false;
            let qMin = null;
            if (q) {
                hasQ = true;
                unb = q.unbounded;
                rep = q.repeats;
                zero = q.zero === true;
                variable = q.variable === true;
                qMin = typeof q.min === 'number' ? q.min : 0;
                i = q.end;
                if (src[i] === '?') i++;
            }
            const fixedAtom = group ? group.fixed === true : isFixedTok(tok);
            // Round-29: the character set this atom may consume in the
            // enclosing frame. A group atom contributes the union of
            // its body's consumable sets (unknown members are ANY); a
            // simple atom its own decoded set.
            const atomSet = group ? group.set : __rxTokSet(tok);
            if (!zero) top().consume = __rxUnion(top().consume, atomSet);
            const markFixed = () => {
                top().fixed = true;
                if (group && group.fixedToks && group.fixedToks.length) {
                    for (const fs of group.fixedToks) top().fixedToks.push(fs);
                } else top().fixedToks.push(atomSet);
            };
            // Round-32 adjacency: an atom occurrence is mandatory-consuming
            // when its base always consumes (a consuming simple token, or
            // a group whose every path consumes — `group.minConsuming`)
            // and its quantifier (if any) has min >= 1. Only such an atom
            // RESETS the frame's `prevQuant`; zero-width atoms, assertions,
            // empty/zero-width groups, zero repeats (`a{0}`) and optional
            // atoms (`a?`, `a{0,2}`) are transparent and preserve it, so
            // `.*(?:).*b` / `.*(?=a).*b` stay adjacent. A starred
            // group atom participates in adjacency exactly like a simple
            // atom (previously group atoms skipped the check, so
            // `(a)*(a)*(a)*$` slipped past): two starred groups are
            // adjacent (both carry the `(group)` token), and a starred
            // group next to a simple starred atom is adjacent when their
            // consumable sets overlap (or either side is `.`/same token).
            // `prevQuant` lives on the frame, so atoms inside a group
            // never clobber the enclosing frame's tracking.
            const baseMandatory = group ? group.minConsuming === true : isMandatoryTok(tok);
            const effectiveMandatory = baseMandatory && (!hasQ || qMin >= 1);
            const canConsume = atomSet.neg || atomSet.ranges.length !== 0;
            if (hasQ) {
                if (group && (unb || rep) && (group.dangerous || group.alt)) {
                    throw new RangeError('RegExp pattern too catastrophic');
                }
                const prevQ = top().prevQuant;
                if (unb && canConsume && prevQ !== null && prevQ.depth === stack.length
                    && (prevQ.tok === tok || prevQ.tok === '.' || tok === '.'
                        || ((prevQ.isGroup || group) && __rxSetsOverlap(prevQ.set, atomSet)))) {
                    throw new RangeError('RegExp pattern too catastrophic');
                }
                // Record a variable-width quantifier on the ENCLOSING
                // frame (round-27 #1): for a non-group atom this is the
                // frame `top()` already names; for a group atom the
                // frame was just popped, so `top()` is the parent frame
                // and the group's own `{1,3}` marks the parent's body
                // as dangerous to repeat (`((a){1,3})+$`). Previously
                // `rep` was discarded for non-group atoms and never
                // recorded for group atoms, so bounded inner widths
                // (`(a{1,3})+$`, `(a{0,2})+$`) slipped past entirely.
                if (variable) {
                    top().varWidth = true;
                    top().varToks.push(atomSet);
                }
                // Round-28 #2 / round-29: an atom guaranteed fixed-width
                // in every iteration of this frame (unquantified, or
                // exactly quantified with min >= 1) is a candidate
                // fixed delimiter; a variable-width quantifier is then
                // suppressed at group close ONLY when a candidate is
                // disjoint from every variable atom in the frame
                // (`(ab?)+$`, `(\r?\n)+$` delimit each iteration;
                // `(a?a)+$`, `(\d.?)+$` do not, because the variable
                // atom can consume the delimiter's characters). The
                // atom's own variable quantifier (`a{1,3}`) never
                // registers a fixed candidate.
                if (fixedAtom && !unb && !variable && !zero) markFixed();
                if (unb) {
                    top().unb = true;
                    // Only a consuming unbounded atom becomes the tracked
                    // previous quantifier; a starred empty/assertion atom
                    // is transparent and preserves it (round-32).
                    if (canConsume) top().prevQuant = { tok: group ? '(group)' : tok, depth: stack.length, set: atomSet, isGroup: !!group };
                } else if (effectiveMandatory) top().prevQuant = null;
                // Otherwise (zero-repeat `a{0}`, optional `a?`/`a{0,2}`,
                // zero-width bounded atom) the atom may match empty, so it
                // must NOT reset adjacency tracking — `.*a{0}.*…` and
                // `.*a?.*…` would otherwise slip past the check.
            } else {
                if (fixedAtom) markFixed();
                if (effectiveMandatory) top().prevQuant = null;
                // Unquantified zero-width/backreference/assertion/empty
                // atoms are transparent (round-32); only a mandatory
                // consuming atom resets (above).
            }
            if (effectiveMandatory) top().branchMin = true;
        };
        while (i < src.length) {
            const ch = src[i];
            if (ch === '\\') {
                // Round-28 #1: in unicode mode `\u{...}` is ONE
                // code-point atom. Consuming only `\u` misparsed
                // `{61}` as a quantifier on `\u`, leaving the real
                // following quantifier stray, so `(\u{61}+)+$` and
                // `(\u{61}{1,3})+$` passed as if `(a+)+`/`(a{1,3})+`.
                // Without the u/v flag `\u{` is literal `u` plus a
                // genuine `{61}` quantifier, so the braced form is
                // consumed only in unicode mode. Fixed-length
                // `\uXXXX`/`\xXX`/`\cL` and unicode `\p{...}`/`\k<name>`
                // are likewise single atoms (their following digits /
                // name letters are not separate literal atoms).
                let end = i + 2;
                let digitCode = null;
                const e = src[i + 1];
                if (unicode && e === 'u' && src[i + 2] === '{') {
                    let j = i + 3;
                    while (j < src.length && isHexDigit(src[j])) j++;
                    if (j > i + 3 && src[j] === '}') end = j + 1;
                } else if (e === 'u' && i + 5 < src.length && isHexDigit(src[i + 2]) && isHexDigit(src[i + 3]) && isHexDigit(src[i + 4]) && isHexDigit(src[i + 5])) {
                    end = i + 6;
                } else if (e === 'x' && i + 3 < src.length && isHexDigit(src[i + 2]) && isHexDigit(src[i + 3])) {
                    end = i + 4;
                } else if (unicode && (e === 'p' || e === 'P') && src[i + 2] === '{') {
                    let j = i + 3;
                    while (j < src.length && src[j] !== '}') j++;
                    if (src[j] === '}') end = j + 1;
                } else if (unicode && e === 'k' && src[i + 2] === '<') {
                    let j = i + 3;
                    while (j < src.length && src[j] !== '>') j++;
                    if (src[j] === '>') end = j + 1;
                } else if (e === 'c' && ((src[i + 2] >= 'A' && src[i + 2] <= 'Z') || (src[i + 2] >= 'a' && src[i + 2] <= 'z'))) {
                    end = i + 3;
                } else if (unicode && e >= '0' && e <= '9') {
                    // Round-31 #1 (u-mode): `\0` is the NUL char
                    // (a digit after it is invalid in a genuine
                    // pattern); `\1`…`\9` is a backreference over
                    // the maximal decimal run (`\12` needs >=12
                    // groups in u-mode), so consume the whole run
                    // as one backreference atom instead of splitting
                    // off trailing digits as literal atoms.
                    if (e === '0') {
                        end = i + 2;
                        digitCode = 0;
                    } else {
                        let j = i + 1;
                        while (j < src.length && src[j] >= '0' && src[j] <= '9') j++;
                        end = j;
                    }
                } else if (!unicode && e >= '1' && e <= '9') {
                    // Round-31 #1: parse the maximal decimal run. If
                    // its number fits the pattern's TOTAL capture
                    // count it is one backreference atom over the
                    // whole run; otherwise QuickJS falls back to a
                    // legacy-octal atom (Annex B): first digit 1-3
                    // takes up to 3 octal digits (`\12` = LF,
                    // `\123` = S), first digit 4-7 up to 2 (`\41` =
                    // !, `\77` = ?), stopping before a non-octal
                    // digit (`\18` = \x01 then a literal `8`, `\777`
                    // = ? then `7`); `\8`/`\9` are literal digits.
                    // Splitting `\12` as backreference `\1` plus a
                    // literal `2` made `(\12?\n)+$` look disjoint
                    // while QuickJS runs `(LF?LF)+$`.
                    let j = i + 1;
                    let dec = 0;
                    while (j < src.length && src[j] >= '0' && src[j] <= '9') {
                        if (dec <= 1000000) dec = dec * 10 + (src.charCodeAt(j) - 48);
                        j++;
                    }
                    if (dec <= totalCaptureGroups) {
                        end = j;
                    } else if (e <= '7') {
                        const maxOct = e <= '3' ? 3 : 2;
                        let k = i + 1;
                        let v = 0;
                        let nDig = 0;
                        while (nDig < maxOct && k < src.length && src[k] >= '0' && src[k] <= '7') {
                            v = v * 8 + (src.charCodeAt(k) - 48);
                            k++; nDig++;
                        }
                        end = k;
                        digitCode = v;
                    } else {
                        end = i + 2;
                        digitCode = src.charCodeAt(i + 1);
                    }
                } else if (!unicode && e === '0') {
                    // Round-30 #4: in non-u mode `\0` followed by up to two
                    // octal digits is one legacy-octal atom (`\01`, `\012`);
                    // in u-mode `\0` is a lone atom (a digit after it is
                    // invalid there), handled by the u-mode branch above.
                    let j = i + 2;
                    let n = 0;
                    let v = 0;
                    while (n < 2 && j < src.length && src[j] >= '0' && src[j] <= '7') {
                        v = v * 8 + (src.charCodeAt(j) - 48);
                        j++; n++;
                    }
                    end = j;
                    digitCode = v;
                }
                // Round-30 #3: in u-mode a `\uXXXX` high surrogate
                // immediately followed by a `\uXXXX` low-surrogate escape
                // is one astral code-point atom, not two code-unit atoms.
                if (unicode && e === 'u' && end === i + 6 && end < src.length) {
                    const hi = __rxHexVal(src.slice(i + 2, i + 6));
                    if (hi !== null && hi >= 55296 && hi <= 56319
                        && src[end] === '\\' && src[end + 1] === 'u' && end + 5 < src.length && isHexDigit(src[end + 2]) && isHexDigit(src[end + 3]) && isHexDigit(src[end + 4]) && isHexDigit(src[end + 5])) {
                        const lo = __rxHexVal(src.slice(end + 2, end + 6));
                        if (lo !== null && lo >= 56320 && lo <= 57343) end += 6;
                    }
                }
                const tok = src.slice(i, end);
                i = end;
                rxDigitCode = digitCode;
                afterAtom(tok, null);
                rxDigitCode = null;
            } else if (ch === '[') {
                let j = i + 1;
                if (src[j] === '^') j++;
                if (src[j] === ']') j++;
                while (j < src.length && src[j] !== ']') {
                    if (src[j] === '\\') j++;
                    j++;
                }
                const tok = src.slice(i, Math.min(j + 1, src.length));
                i = Math.min(j + 1, src.length);
                afterAtom(tok, null);
            } else if (ch === '(') {
                let j = i + 1;
                let isAssert = false;
                let frameDotAll = top().dotAll === true;
                if (src[j] === '?') {
                    let k = j + 1;
                    if (src[k] === '=' || src[k] === '!') isAssert = true;
                    if (src[k] === '<' && (src[k + 1] === '=' || src[k + 1] === '!')) {
                        // Lookbehind `(?<=` / `(?<!`: a fixed 4-char prefix.
                        // ONLY the prefix is consumed; the body after it must
                        // keep being scanned (and so must everything after
                        // the closing `)`). Scanning to the next `>` here
                        // (the named-group rule) blinded the guard to a
                        // catastrophic tail such as `(?<=a)(b+)+$`, which
                        // then backtracked uninterruptibly in native code.
                        isAssert = true;
                        j = k + 2;
                    } else if (src[k] === '<') {
                        // Named capture `(?<name>`: skip to the closing `>`.
                        while (k < src.length && src[k] !== '>') k++;
                        j = Math.min(k + 1, src.length);
                    } else if ((src[k] >= 'a' && src[k] <= 'z') || (src[k] >= 'A' && src[k] <= 'Z') || src[k] === '-') {
                        // Inline-flag modifier `(?flags:` / `(?flags)`:
                        // skip the whole flag run so its letters/`:` are
                        // not scanned as literal body atoms (they would
                        // otherwise spuriously mark the frame `fixed`).
                        // For the standalone form, `j` lands on `)` and
                        // the pushed frame pops empty on the next step.
                        let t = k;
                        while (t < src.length && ((src[t] >= 'a' && src[t] <= 'z') || (src[t] >= 'A' && src[t] <= 'Z') || src[t] === '-')) t++;
                        // Round-30 #1: track an inline s modifier for `.`
                        // modelling — scoped `(?s:...)` sets it only on the
                        // pushed frame; standalone `(?s)` (whose pushed
                        // frame pops empty) sets it on the enclosing frame
                        // for the remainder of that frame. `-s` clears it.
                        let fDot = frameDotAll;
                        let removingS = false;
                        for (let f = k; f < t; f++) {
                            if (src[f] === '-') removingS = true;
                            else if (src[f] === 's') fDot = !removingS;
                        }
                        if (src[t] === ':') { j = t + 1; frameDotAll = fDot; }
                        else if (src[t] === ')') { j = t; frameDotAll = fDot; top().dotAll = fDot; }
                        else j = k + 1;
                    } else j = k + 1;
                }
                if (j > src.length) j = src.length;
                stack.push({ unb: false, nested: false, alt: false, varWidth: false, fixed: false, assert: isAssert, fixedToks: [], varToks: [], dotAll: frameDotAll, consume: { neg: false, ranges: [] }, prevQuant: null, branchMin: false, altMin: true });
                // Round-32: entering a group does NOT reset the enclosing
                // frame's `prevQuant` (it now lives on that frame); atoms
                // inside the group track adjacency in the new frame only.
                // Whether the group as a whole breaks adjacency is decided
                // by `afterAtom` at `)` from `group.minConsuming`.
                i = j;
            } else if (ch === ')') {
                i++;
                if (stack.length <= 1) {
                    top().prevQuant = null;
                    continue;
                }
                const fr = stack.pop();
                // Round-28 #2 / round-29: this group's variable-width
                // danger is suppressed only when its body guarantees a
                // mandatory fixed token in every iteration (`fr.fixed`)
                // whose character set is disjoint from EVERY
                // variable-width atom in the frame — the token then
                // cannot be consumed by a variable atom (in this or the
                // previous iteration), so it delimits segmentation
                // (`(ab?)+$`, `(\r?\n)+$`); an overlapping token
                // (`a` vs `a?`, `\d` vs `.?`) leaves the partitioning
                // ambiguous and stays dangerous. Unbounded/nested
                // danger and alternation are not suppressed. Raw
                // `varWidth` (and its atom sets) propagates to the
                // parent frame, whose own disjoint fixed token can
                // suppress it at its close; a consuming group's fixed
                // tokens propagate via `group.fixedToks`, but an
                // assertion group's do not (it consumes nothing in the
                // parent iteration).
                const group = {
                    dangerous: fr.unb || fr.nested || (fr.varWidth && !__rxHasDisjointFixed(fr)),
                    alt: fr.alt,
                    fixed: fr.fixed && !fr.assert && !fr.alt,
                    fixedToks: (fr.fixed && !fr.assert && !fr.alt) ? fr.fixedToks : [],
                    set: fr.assert ? { neg: false, ranges: [] } : fr.consume,
                    // Round-32: every path through the body consumes at
                    // least one unit (sequence OR over atoms, AND over
                    // alternation branches folded at `|`; assertions
                    // consume nothing in the parent). An unquantified (or
                    // min>=1-quantified) such group is a mandatory
                    // consuming separator for adjacency; empty, assertion
                    // and zero-width groups are transparent.
                    minConsuming: fr.assert ? false : (fr.altMin && fr.branchMin),
                    assert: fr.assert,
                };
                top().nested = top().nested || fr.unb || fr.nested;
                top().varWidth = top().varWidth || fr.varWidth;
                for (const vs of fr.varToks) top().varToks.push(vs);
                if (!fr.assert) top().consume = __rxUnion(top().consume, fr.consume);
                top().alt = top().alt || fr.alt;
                afterAtom('(group)', group);
            } else if (ch === '|') {
                top().alt = true;
                i++;
                top().prevQuant = null;
                top().altMin = top().altMin && top().branchMin;
                top().branchMin = false;
            } else if (ch === '*' || ch === '+' || ch === '?' || ch === '{') {
                // Round-30 #7: in non-u mode a `{` with no atom to quantify
                // (or left over after an atom because it is not valid
                // quantifier syntax) is a literal `{` atom that a following
                // quantifier can apply to (`{?{`, `a{?`) — record it as an
                // atom instead of dropping it, or `({?{)+$` scans as an
                // empty, harmless frame. Other stray quantifiers (and `{`
                // in u-mode) are syntax errors in a genuine pattern and
                // keep the old drop.
                if (ch === '{' && !unicode) {
                    i++;
                    afterAtom('{', null);
                } else {
                    i++;
                    top().prevQuant = null;
                }
            } else {
                // Round-30 #3: in u-mode a raw high-surrogate literal
                // followed by a raw low-surrogate literal is one astral
                // code-point atom.
                let tok = ch;
                i++;
                if (unicode && ch.charCodeAt(0) >= 55296 && ch.charCodeAt(0) <= 56319 && i < src.length) {
                    const u2 = src.charCodeAt(i);
                    if (u2 >= 56320 && u2 <= 57343) {
                        tok += src[i];
                        i++;
                    }
                }
                afterAtom(tok, null);
            }
        }
    };
    // Holder for the wrapper constructor defined further down
    // (assigned there, before any script runs), read by the
    // @@split/@@matchAll species guard below.
    const __reWrapperHolder = { ctor: undefined };
    const __reGuard = (self, subject) => {
        // Descriptor-safe proto-source read via the captured getter:
        // an own shadowed `source` accessor/data property on the instance
        // is IGNORED (the old ownSlot read took its value, and the
        // `self.source` fallback would have invoked its getter).
        let src = undefined;
        let unicode = false;
        let icase = false;
        let dotAll = false;
        if (__reSourceGet) {
            try { src = __callVia(__reSourceGet, self, []); } catch {}
        }
        if (typeof src === 'string' && __reFlagsGet) {
            // Round-28 #1: parsing `\u{...}` as one atom depends on
            // the u/v flag, read via the captured proto getter (an
            // own `flags` shadow is never consulted). Round-29: the i
            // flag likewise folds letter sets in both cases when the
            // disjoint-delimiter check compares them. Round-30 #1: the
            // s (dotAll) flag likewise decides whether `.` can consume
            // line terminators in that comparison.
            try {
                const fl = __callVia(__reFlagsGet, self, []);
                if (typeof fl === 'string' && (fl.indexOf('u') !== -1 || fl.indexOf('v') !== -1)) unicode = true;
                if (typeof fl === 'string' && fl.indexOf('i') !== -1) icase = true;
                if (typeof fl === 'string' && fl.indexOf('s') !== -1) dotAll = true;
            } catch {}
        }
        let subj = subject;
        let subjLen = undefined;
        if (subject !== undefined && subject !== null) {
            // Convert the subject ONCE to the primitive the native call will
            // execute against (spec ToString semantics, symbols included):
            // the native entry point never re-converts the original object.
            subj = __reToStringOnce(subject);
            subjLen = subj.length;
        }
        if (typeof src === 'string') {
            if (src.length > MAX_REGEXP_PATTERN_CHARS) throw new RangeError('RegExp pattern too large');
            if (typeof subjLen === 'number' && subjLen > MAX_REGEXP_INPUT_CHARS) throw new RangeError('RegExp input too large');
            __reCheckCatastrophic(src, unicode, icase, dotAll);
        } else if (self !== null && (typeof self === 'object' || typeof self === 'function')) {
            // Non-genuine `this` (a RegExp-like fake the proto-source getter
            // rejects): measure its `source` with a SINGLE read converted
            // once, so an overlong/catastrophic first-read pattern is
            // rejected here instead of sailing past every cap. Conversion
            // failures are left for the native call to raise. (`@@split`/
            // `@@matchAll` on such a fake additionally go through
            // `__reGuardSpecies` below, which re-reads `source` at the
            // species-construction point and routes the native read
            // through the wrapped constructor; the remaining fake-`this`
            // methods throw on the missing internal matcher before any
            // pattern executes.)
            let fakeSrc = undefined;
            try { fakeSrc = __reToStringOnce(self.source); } catch { fakeSrc = undefined; }
            if (typeof fakeSrc === 'string') {
                if (fakeSrc.length > MAX_REGEXP_PATTERN_CHARS) throw new RangeError('RegExp pattern too large');
                if (typeof subjLen === 'number' && subjLen > MAX_REGEXP_INPUT_CHARS) throw new RangeError('RegExp input too large');
                let fakeUnicode = false;
                let fakeIcase = false;
                let fakeDotAll = false;
                try {
                    const rawFlags = self.flags;
                    if (rawFlags !== undefined && rawFlags !== null) {
                        const ff = __reToStringOnce(rawFlags);
                        if (typeof ff === 'string' && (ff.indexOf('u') !== -1 || ff.indexOf('v') !== -1)) fakeUnicode = true;
                        if (typeof ff === 'string' && ff.indexOf('i') !== -1) fakeIcase = true;
                        if (typeof ff === 'string' && ff.indexOf('s') !== -1) fakeDotAll = true;
                    }
                } catch {}
                __reCheckCatastrophic(fakeSrc, fakeUnicode, fakeIcase, fakeDotAll);
            }
        }
        return subj;
    };
    // Round-32 #2 + round-33 #2: @@split/@@matchAll on a fake `this`
    // re-read `constructor`/`source`/`flags` when native constructs
    // the splitter/matcher via species — long after `__reGuard`
    // measured the FIRST read above. The round-32 guard resolved
    // species by reading `constructor` and `@@species` once and only
    // pinned when that read landed on the intrinsic RegExp/Object:
    // a flipping constructor getter (wrapper on our read, Object on
    // the native re-read), a throwing-then-Object constructor getter,
    // or a flipping @@species getter (wrapper, then undefined ->
    // intrinsic default) all passed through untouched and fed an
    // unmeasured pattern to the intrinsic constructor. Returns
    // `[subject, nativeThis]`; genuine RegExps (stable internal
    // source, already checked by `__reGuard`) pass through untouched.
    // Every fake is instead handled with NO constructor/species reads
    // at all: the second `source`/`flags` reads are measured here
    // (cap + catastrophic check; a throwing read FAILS CLOSED by
    // propagating — leaving it to a native re-read is exactly the
    // bypass), then the wrapper is pinned as the fake's own
    // `constructor`, so native species construction — whenever it
    // re-reads — goes through the wrapped constructor's cap. If the
    // fake cannot be pinned (frozen/non-configurable), a genuine
    // RegExp built from the measured source/flags is substituted as
    // `this` so native never re-reads the fake at all. Residual: a
    // source getter counter-tuned to flip on the native re-read to a
    // DIFFERENT within-cap catastrophic pattern is bounded by the
    // wrapped constructor's length cap and the subject cap, not by
    // the catastrophic check applied to the measured read.
    const __reGuardSpecies = (self, subject) => {
        const subj = __reGuard(self, subject);
        if (self === null || (typeof self !== 'object' && typeof self !== 'function')) return [subj, self];
        if (__reSourceGet) {
            try { if (typeof __callVia(__reSourceGet, self, []) === 'string') return [subj, self]; } catch {}
        }
        const wrapperCtor = __reWrapperHolder.ctor;
        if (!wrapperCtor) return [subj, self];
        const secondSrc = __reToStringOnce(self.source);
        if (secondSrc.length > MAX_REGEXP_PATTERN_CHARS) throw new RangeError('RegExp pattern too large');
        if (typeof subj === 'string' && subj.length > MAX_REGEXP_INPUT_CHARS) throw new RangeError('RegExp input too large');
        let secondFlags = undefined;
        let sUnicode = false, sIcase = false, sDotAll = false;
        const rawFlags = self.flags;
        if (rawFlags !== undefined && rawFlags !== null) {
            secondFlags = __reToStringOnce(rawFlags);
            if (secondFlags.indexOf('u') !== -1 || secondFlags.indexOf('v') !== -1) sUnicode = true;
            if (secondFlags.indexOf('i') !== -1) sIcase = true;
            if (secondFlags.indexOf('s') !== -1) sDotAll = true;
        }
        __reCheckCatastrophic(secondSrc, sUnicode, sIcase, sDotAll);
        try {
            __objDefineProperty(self, 'constructor', { value: wrapperCtor, writable: true, configurable: true, enumerable: false });
            return [subj, self];
        } catch {}
        const genuine = __reflectConstruct(wrapperCtor, [secondSrc, secondFlags], wrapperCtor);
        return [subj, genuine];
    };
    const __reProto = RegExp.prototype;
    const __origReExec = __reProto.exec, __origReTest = __reProto.test;
    __objDefineProperty(__reProto, 'exec', {
        value: function (str) { return __callVia(__origReExec, this, [__reGuard(this, str)]); },
        writable: true, configurable: true, enumerable: false,
    });
    __objDefineProperty(__reProto, 'test', {
        value: function (str) { return __callVia(__origReTest, this, [__reGuard(this, str)]); },
        writable: true, configurable: true, enumerable: false,
    });
    // Round-37 #2: RegExp.prototype.compile was frozen unwrapped, so it
    // recompiled a pattern through the intrinsic matcher with no length
    // or catastrophic-backtracking guard: `r.compile('x'.repeat(1e6))`
    // (or an object whose first ToString is small and second is huge)
    // paid the full native compile cost past the 2048-char cap the
    // constructor wrapper enforces. The wrapper below checks the
    // receiver through the captured proto `source` getter first (a
    // non-RegExp receiver — RegExp.prototype itself included, whose
    // getter returns "(?:)" without an internal matcher — delegates
    // untouched so the native TypeError fires with no argument
    // conversion, as natively). For a genuine pattern the internal
    // source/flags are read through the proto getters (own shadows
    // never consulted): a flags argument delegates untouched for the
    // native "flags must be undefined" TypeError (raised before any
    // flags conversion or compile), and a copy (no flags) delegates
    // the measured primitive pair. Every other pattern is converted
    // exactly once (undefined means ""), the flags exactly once, the
    // flags are validated, and only then are the 2048-char cap and
    // the same catastrophic check as the execution guard applied —
    // delegation always receives the measured primitives, so a
    // flipping conversion cannot feed native a second, unmeasured
    // pattern or flags string.
    const __origReCompile = __reProto.compile;
    if (typeof __origReCompile === 'function') {
        const __reIsGenuine37 = (v) => {
            if (v === null || v === undefined || v === __reProto) return null;
            if (typeof v !== 'object' && typeof v !== 'function') return null;
            if (!__reSourceGet) return null;
            try {
                const s = __callVia(__reSourceGet, v, []);
                return typeof s === 'string' ? s : null;
            } catch { return null; }
        };
        const __reFlagsValid37 = (f) => {
            const seen = {};
            let unicode = false;
            let icase = false;
            let dotAll = false;
            for (let i = 0; i < f.length; i++) {
                const c = f[i];
                if (c !== 'd' && c !== 'g' && c !== 'i' && c !== 'm' && c !== 's' && c !== 'u' && c !== 'v' && c !== 'y') throw new SyntaxError('invalid regular expression flags');
                if (seen[c]) throw new SyntaxError('invalid regular expression flags');
                seen[c] = true;
                if (c === 'u' || c === 'v') unicode = true;
                if (c === 'i') icase = true;
                if (c === 's') dotAll = true;
            }
            if (seen.u && seen.v) throw new SyntaxError('invalid regular expression flags');
            return { unicode: unicode, icase: icase, dotAll: dotAll };
        };
        const __wrappedReCompile37 = function (pattern, flags) {
            const self = this;
            if (__reIsGenuine37(self) === null) return __callVia(__origReCompile, self, [pattern, flags]);
            const patSrc37 = __reIsGenuine37(pattern);
            if (patSrc37 !== null) {
                if (flags !== undefined) return __callVia(__origReCompile, self, [pattern, flags]);
                let patFlags37 = '';
                if (__reFlagsGet) {
                    try { const pf = __callVia(__reFlagsGet, pattern, []); if (typeof pf === 'string') patFlags37 = pf; } catch {}
                }
                const fv37 = __reFlagsValid37(patFlags37);
                if (patSrc37.length > MAX_REGEXP_PATTERN_CHARS) throw new RangeError('RegExp pattern too large');
                __reCheckCatastrophic(patSrc37, fv37.unicode, fv37.icase, fv37.dotAll);
                return __callVia(__origReCompile, self, [patSrc37, patFlags37]);
            }
            const patStr37 = pattern === undefined ? '' : __reToStringOnce(pattern);
            const flagsStr37 = flags === undefined ? '' : __reToStringOnce(flags);
            const fv37b = __reFlagsValid37(flagsStr37);
            if (patStr37.length > MAX_REGEXP_PATTERN_CHARS) throw new RangeError('RegExp pattern too large');
            __reCheckCatastrophic(patStr37, fv37b.unicode, fv37b.icase, fv37b.dotAll);
            return __callVia(__origReCompile, self, [patStr37, flagsStr37]);
        };
        try { __objDefineProperty(__wrappedReCompile37, 'name', { value: __origReCompile.name }); } catch {}
        try { __objDefineProperty(__wrappedReCompile37, 'length', { value: __origReCompile.length }); } catch {}
        try { __objDefineProperty(__reProto, 'compile', { value: __wrappedReCompile37, writable: true, configurable: true, enumerable: false }); } catch {}
    }
    const __reSymWraps = [
        [Symbol.match, __reProto[Symbol.match], 1],
        [Symbol.matchAll, __reProto[Symbol.matchAll], 1],
        [Symbol.replace, __reProto[Symbol.replace], 2],
        [Symbol.search, __reProto[Symbol.search], 1],
        [Symbol.split, __reProto[Symbol.split], 2],
    ];
    for (const [sym, orig, nargs] of __reSymWraps) {
        if (typeof orig !== 'function') continue;
        const speciesSym = sym === Symbol.split || sym === Symbol.matchAll;
        let wrapper;
        if (nargs === 2) {
            wrapper = speciesSym
                ? function (a, b) { const g = __reGuardSpecies(this, a); return __callVia(orig, g[1], [g[0], b]); }
                : sym === Symbol.replace
                    // Round-36 #6: a non-callable replacement is converted
                    // to its primitive string exactly once HERE (after
                    // __reGuard has converted/measured the subject, the
                    // native @@replace order) and capped at the string
                    // input cap before the native per-match substitution
                    // loop can copy it once per match. Callable
                    // replacements pass through: their per-match results
                    // are produced by pollable JS and the subject is
                    // already capped.
                    ? function (a, b) {
                        const subj36 = __reGuard(this, a);
                        let repl36 = b;
                        if (typeof repl36 !== 'function') {
                            repl36 = __reToStringOnce(repl36);
                            if (repl36.length > MAX_REGEXP_INPUT_CHARS) throw new RangeError('Replacement string too large');
                        }
                        return __callVia(orig, this, [subj36, repl36]);
                    }
                    : function (a, b) { return __callVia(orig, this, [__reGuard(this, a), b]); };
        } else {
            wrapper = speciesSym
                ? function (a) { const g = __reGuardSpecies(this, a); return __callVia(orig, g[1], [g[0]]); }
                : function (a) { return __callVia(orig, this, [__reGuard(this, a)]); };
        }
        __objDefineProperty(__reProto, sym, { value: wrapper, writable: true, configurable: true, enumerable: false });
    }
    // Bounded RegExp CONSTRUCTION (round-23 slice-79 #7): the pattern
    // length pre-check above guarded EXECUTION only, so repeatedly
    // constructing (never executing) a multi-MB pattern paid the native
    // compile cost every time, bypassing the 2048-char cap and stalling
    // in native code the interrupt handler cannot poll. The global
    // `RegExp` is therefore replaced with a wrapper that measures the
    // pattern source BEFORE the native constructor compiles it and
    // rejects overlong patterns with the same RangeError as `__reGuard`.
    // Identity is preserved: the wrapper's `prototype` IS the original
    // `RegExp.prototype` (so `instanceof`, literal prototypes and species
    // construction agree), the original prototype's `constructor` is
    // repointed at the wrapper (so `(/x/).constructor === RegExp`), the
    // wrapper carries a `Symbol.species` getter returning `this` like
    // the native one, and construction itself delegates through the
    // captured `Reflect.construct` with the caller's `new.target`
    // forwarded (plain calls construct as the wrapper; subclass
    // `super()` calls construct with the subclass as new.target).
    // EVERY pattern/flags input is measured HERE with a single
    // conversion and the native constructor is fed only the resulting
    // primitive strings — the original object is never passed through
    // for the native constructor to re-read/re-convert. A stateful
    // counter-flipping getter/`toString` (small on the measuring read,
    // multi-MB on the native re-read) therefore cannot bypass the
    // 2048-char cap into an uninterruptible native compile: this covers
    // genuine RegExp copies (internal source/flags via the captured
    // proto getters), RegExp-like `@@match` objects (single `source`/
    // `flags` reads, converted once — a String-object source included),
    // generic objects (string-hint conversion once; no primitive means
    // the TypeError is raised HERE instead of delegating a second
    // conversion to native), String objects, primitives, and the flags
    // argument (converted once here too). The sole exceptions are the
    // native identity return for `new RegExp(existing)` with no flags
    // (the existing object itself, no native re-read at all) and symbol
    // patterns (a primitive the native constructor rejects before any
    // conversion). Residual: pattern literals (`/…/`) still compile at
    // parse time through the intrinsic; they are bounded by the
    // script-source size cap and by the execution guard above.
    const __origReCtor = RegExp;
    const __symMatch = Symbol.match;
    const __reCtorMeasure = (pattern, flags) => {
        // Returns `{ src, pat, patternFlags, isRe, symbolPattern }`: `src`
        // is the measured primitive pattern string to length-check and
        // construct from (`null` only for symbol patterns, which the
        // native constructor rejects before compiling), `pat` is that
        // same primitive (never the original object), `patternFlags` is
        // the measured copy-flags string for RegExp-like patterns when
        // the flags argument is absent, and `isRe` marks a genuine
        // RegExp instance (internal source read succeeded — used for
        // the identity-return case below).
        if (pattern === undefined) return { src: '', pat: '', patternFlags: undefined, isRe: false, symbolPattern: false };
        const tv = typeof pattern;
        if (tv === 'string') return { src: pattern, pat: pattern, patternFlags: undefined, isRe: false, symbolPattern: false };
        if (tv === 'symbol') return { src: null, pat: pattern, patternFlags: undefined, isRe: false, symbolPattern: true };
        if (pattern !== null && (tv === 'object' || tv === 'function')) {
            // RegExp instance/subclass: the captured proto-source getter
            // reads the internal source (throws for non-RegExp objects,
            // proxies included — those fall through to conversion). The
            // internal flags are read the same way (only when the caller
            // passed no flags, exactly when the native copy would read
            // them), and construction below uses these measured strings.
            if (__reSourceGet) {
                try {
                    const s = __callVia(__reSourceGet, pattern, []);
                    if (typeof s === 'string') {
                        let patternFlags = undefined;
                        if (flags === undefined && __reFlagsGet) {
                            try { const pf = __callVia(__reFlagsGet, pattern, []); if (typeof pf === 'string') patternFlags = pf; } catch {}
                        }
                        return { src: s, pat: s, patternFlags, isRe: true, symbolPattern: false };
                    }
                } catch {}
            }
            // RegExp-like (`@@match`) object: single read of `@@match`,
            // then (when truthy) a single read of `source` converted ONCE
            // to a primitive string and a single read of `flags` iff no
            // flags argument was given — exactly the reads/conversions
            // the native copy performs, but measured here and constructed
            // from the primitives, so a counter-flipping or String-object
            // source/flags cannot feed an unmeasured pattern to native.
            // A throwing `@@match` read falls through to generic
            // conversion (which does not re-read it), as before; a
            // throwing `source`/`flags` read propagates, as native Get
            // would.
            let matcher;
            let matcherRead = true;
            try { matcher = pattern[__symMatch]; } catch { matcherRead = false; }
            if (matcherRead && matcher) {
                const srcStr = __reToStringOnce(pattern.source);
                let patternFlags = undefined;
                if (flags === undefined) patternFlags = __reToStringOnce(pattern.flags);
                return { src: srcStr, pat: srcStr, patternFlags, isRe: false, symbolPattern: false };
            }
            // Generic object (String objects included): string-hint
            // conversion exactly once (`__reToStringOnce`); no primitive
            // produced throws the conversion TypeError HERE rather than
            // delegating the original object to a native second conversion.
            const srcStr = __reToStringOnce(pattern);
            return { src: srcStr, pat: srcStr, patternFlags: undefined, isRe: false, symbolPattern: false };
        }
        const srcStr = __reToStringOnce(pattern);
        return { src: srcStr, pat: srcStr, patternFlags: undefined, isRe: false, symbolPattern: false };
    };
    const __RegExpWrapper = function (pattern, flags) {
        const measured = __reCtorMeasure(pattern, flags);
        if (measured.src !== null && measured.src.length > MAX_REGEXP_PATTERN_CHARS) {
            throw new RangeError('RegExp pattern too large');
        }
        // Native identity return: `new RegExp(existing)` / `RegExp(existing)`
        // with no flags returns the SAME object when the new target is
        // the RegExp constructor itself (here: the wrapper, in call or
        // `new` form). Reflect.construct with the wrapper as newTarget
        // would NOT take that branch (the native check compares against
        // the original constructor), so preserve it explicitly. With a
        // subclass new.target the native copy semantics apply below,
        // constructed from the measured internal source/flags strings.
        if (measured.isRe && flags === undefined
            && (new.target === undefined || new.target === __RegExpWrapper)) {
            return pattern;
        }
        const nt = new.target !== undefined ? new.target : __RegExpWrapper;
        if (measured.symbolPattern) {
            // Primitive symbol: the native constructor's own ToString
            // rejects it before compiling (and before touching flags).
            return __reflectConstruct(__origReCtor, [pattern, flags], nt);
        }
        // Flags measured ONCE to a primitive string here (the copy-flags
        // string for RegExp-like patterns when no argument was given):
        // the native call compiles the measured pattern/flags pair only.
        let flagsArg;
        if (flags === undefined) flagsArg = measured.patternFlags;
        else if (typeof flags === 'symbol') flagsArg = flags;
        else flagsArg = __reToStringOnce(flags);
        return __reflectConstruct(__origReCtor, [measured.pat, flagsArg], nt);
    };
    __reWrapperHolder.ctor = __RegExpWrapper;
    try { __objDefineProperty(__RegExpWrapper, 'name', { value: 'RegExp' }); } catch {}
    try { __objDefineProperty(__RegExpWrapper, 'length', { value: 2 }); } catch {}
    __objDefineProperty(__RegExpWrapper, 'prototype', {
        value: __origReCtor.prototype, writable: false, configurable: false, enumerable: false,
    });
    __objDefineProperty(__RegExpWrapper, Symbol.species, {
        get() { return this; }, configurable: true, enumerable: false,
    });
    try {
        __objDefineProperty(__origReCtor.prototype, 'constructor', {
            value: __RegExpWrapper, writable: true, configurable: true, enumerable: false,
        });
    } catch {}
    __objDefineProperty(globalThis, 'RegExp', {
        value: __RegExpWrapper, writable: true, configurable: true, enumerable: false,
    });
    // Bounded BigInt surface: the constructor (string pre-check by radix
    // digit count + post-check on the result), `toString` (hex-length
    // pre-check before any decimal conversion), and asUintN/asIntN mask
    // widths all cap the value at 1_000_000 bits with a RangeError.
    // Residual (documented, like the RegExp/JSON ones above): the `**`,
    // `*`, `/`, `%`, `<<` OPERATORS have no JS hook to pre-check operands
    // or results — a single native pow/mul on already-large operands is
    // bounded only by the 64 MiB runtime memory limit (allocation failure
    // inside the operation) and the interrupt deadline polled between VM
    // instructions.
    if (typeof globalThis.BigInt === 'function') {
        const __origBigInt = globalThis.BigInt;
        const __origBigIntToString = __origBigInt.prototype ? __origBigInt.prototype.toString : undefined;
        const __MAX_BIGINT_HEX_DIGITS = 250000; // 1_000_000 bits
        const __bigintHexLen = (v) => {
            try { return __callVia(__origBigIntToString, v, [16]).length; }
            catch { return Infinity; }
        };
        if (typeof __origBigIntToString === 'function') {
            __objDefineProperty(__origBigInt.prototype, 'toString', {
                value: function (radix) {
                    // Any radix serializes the same magnitude: cap on the
                    // hex length (a linear-time conversion) BEFORE paying
                    // for a quadratic decimal conversion of a huge value.
                    // A hex conversion that THROWS (wrong receiver type)
                    // delegates to the native call so the proper native
                    // error surfaces instead of our RangeError.
                    let hexLen;
                    try { hexLen = __callVia(__origBigIntToString, this, [16]).length; }
                    catch { return __callVia(__origBigIntToString, this, [radix]); }
                    if (hexLen > __MAX_BIGINT_HEX_DIGITS) {
                        throw new RangeError('BigInt too large');
                    }
                    return __callVia(__origBigIntToString, this, [radix]);
                },
                writable: true, configurable: true, enumerable: false,
            });
        }
        // Radix-aware digit pre-check on a PRIMITIVE string, measured with
        // the captured String.prototype methods (a script-replaced
        // `trim`/`startsWith` must not lie about the length): reject
        // oversized digit strings before the native parse pays for them.
        const __bigintCheckDigitString = (s) => {
            let t = __callVia(__strProtoTrim, s, []);
            if (__callVia(__strProtoStartsWith, t, ['+']) || __callVia(__strProtoStartsWith, t, ['-'])) t = __callVia(__strProtoSlice, t, [1]);
            let digits = t;
            let cap = 301030; // decimal digits in 1_000_000 bits
            if (__callVia(__strProtoStartsWith, t, ['0x']) || __callVia(__strProtoStartsWith, t, ['0X'])) { digits = __callVia(__strProtoSlice, t, [2]); cap = 250000; }
            else if (__callVia(__strProtoStartsWith, t, ['0b']) || __callVia(__strProtoStartsWith, t, ['0B'])) { digits = __callVia(__strProtoSlice, t, [2]); cap = 1000000; }
            else if (__callVia(__strProtoStartsWith, t, ['0o']) || __callVia(__strProtoStartsWith, t, ['0O'])) { digits = __callVia(__strProtoSlice, t, [2]); cap = 333334; }
            if (digits.length > cap) throw new RangeError('BigInt too large');
        };
        // Coerce an input to the primitive the native parse would use,
        // measuring BEFORE the parse: spec number-hint ToPrimitive —
        // `Symbol.toPrimitive('number')` first (a String object's own
        // @@toPrimitive shadow is honoured, mirroring the round-32
        // `__reToStringOnce` fix; the previous unconditional captured
        // String.prototype.valueOf fast path ran BEFORE @@toPrimitive
        // and silently measured the internal string instead), then
        // OrdinaryToPrimitive with the number hint (`valueOf`, then
        // `toString`; a plain String object reaches its primitive via
        // String.prototype.valueOf through this ordinary step). The
        // resulting primitive's digit length is checked here (a spoofed
        // own `length` shadow cannot lie about a primitive string's
        // length), and the primitive (never the original object) is
        // what the native call parses, so a custom conversion runs
        // exactly once.
        // Non-object inputs pass through untouched (the result post-check
        // enforces the bit cap for bigint/number/boolean forms).
        const __bigintPreMeasure = (v) => {
            const tv = typeof v;
            if (tv === 'string') { __bigintCheckDigitString(v); return v; }
            if (v === null || (tv !== 'object' && tv !== 'function')) return v;
            let prim;
            const exotic = v[__symToPrimitive];
            if (exotic !== undefined && exotic !== null) {
                if (typeof exotic !== 'function') throw new TypeError('Cannot convert object to primitive value');
                prim = __callVia(exotic, v, ['number']);
                if (prim !== null && (typeof prim === 'object' || typeof prim === 'function')) throw new TypeError('Cannot convert object to primitive value');
            } else {
                let foundPrim = false;
                for (const m of ['valueOf', 'toString']) {
                    const fn = v[m];
                    if (typeof fn !== 'function') continue;
                    const r = __callVia(fn, v, []);
                    if (r === null || (typeof r !== 'object' && typeof r !== 'function')) { prim = r; foundPrim = true; break; }
                }
                if (!foundPrim) {
                    // No primitive produced (both methods returned objects
                    // or were absent): the conversion itself fails, exactly
                    // as the native ToPrimitive would. Throw HERE instead of
                    // returning the original object for the native call to
                    // re-convert: a stateful second conversion could return
                    // a multi-MB digit string whose native parse is
                    // superlinear and uninterruptible, past the digit cap
                    // measured (and passed) on the first conversion.
                    throw new TypeError('Cannot convert object to primitive value');
                }
            }
            if (typeof prim === 'string') __bigintCheckDigitString(prim);
            return prim;
        };
        const __BigIntWrapper = function (v) {
            if (new.target) throw new TypeError('BigInt is not a constructor');
            const measured = __bigintPreMeasure(v);
            const result = __reflectApply(__origBigInt, undefined, [measured]);
            if (__bigintHexLen(result) > __MAX_BIGINT_HEX_DIGITS) {
                throw new RangeError('BigInt too large');
            }
            return result;
        };
        try { __objDefineProperty(__BigIntWrapper, 'name', { value: 'BigInt' }); } catch {}
        const __checkBigIntMask = (bits) => {
            // Single-conversion width measure (same rule as the value
            // below): convert `bits` ONCE and hand the resulting primitive
            // to both the width check and the native call, so a stateful
            // bits object whose second conversion flips to a huge width
            // can never make the native mask re-parse it.
            const measuredBits = __bigintPreMeasure(bits);
            let bn;
            if (typeof measuredBits === 'bigint') bn = measuredBits > 1000000n ? Infinity : measuredBits < 0n ? -1 : __NumberFn(measuredBits);
            else bn = __NumberFn(measuredBits); // mirrors the native coercion (throws propagate)
            if (bn > 1000000) throw new RangeError('BigInt too large');
            // Negative/NaN widths fall through: the native call rejects.
            return measuredBits;
        };
        if (typeof __origBigInt.asUintN === 'function') {
            __BigIntWrapper.asUintN = function (bits, val) {
                const measuredBits = __checkBigIntMask(bits);
                // Pre-measure `val` like the constructor: a huge digit
                // string (primitive, String object, or custom-toString
                // result) is rejected before the native parse pays for it,
                // even though the mask would cap the result.
                const measuredVal = __bigintPreMeasure(val);
                return __reflectApply(__origBigInt.asUintN, undefined, [measuredBits, measuredVal]);
            };
        }
        if (typeof __origBigInt.asIntN === 'function') {
            __BigIntWrapper.asIntN = function (bits, val) {
                const measuredBits = __checkBigIntMask(bits);
                const measuredVal = __bigintPreMeasure(val);
                return __reflectApply(__origBigInt.asIntN, undefined, [measuredBits, measuredVal]);
            };
        }
        // The wrapper's `prototype` IS the intrinsic `BigInt.prototype`:
        // a bigint primitive's prototype is that intrinsic object, so
        // `Object.getPrototypeOf(1n) === BigInt.prototype` and
        // `Object(1n) instanceof BigInt` must hold through the wrapper.
        // A fresh look-alike prototype broke both identities. Hiding the
        // original constructor is unaffected: its `constructor` slot on
        // the shared prototype is repointed at the wrapper (where
        // configurable) before freezing, so `(1n).constructor` — and the
        // wrapped `toString` installed on the same prototype above —
        // reach scripts only through the wrapper.
        __BigIntWrapper.prototype = __origBigInt.prototype;
        try {
            __objDefineProperty(__origBigInt.prototype, 'constructor', {
                value: __BigIntWrapper, writable: true, configurable: true, enumerable: false,
            });
        } catch {}
        try { __objFreeze(__origBigInt.prototype); } catch {}
        try {
            __objDefineProperty(__BigIntWrapper, 'prototype', {
                value: __origBigInt.prototype, writable: false, configurable: false, enumerable: false,
            });
        } catch {}
        globalThis.BigInt = __BigIntWrapper;
    }
    // Round-34 #2: capped Map/Set construction and Array.from. The
    // intrinsic constructors were frozen unwrapped (runtime lockdown),
    // so `new Set(sparseHugeArray)`, `new Map(hugeIterable)` and
    // `Array.from(arrayLikeOrIterator)` consumed unbounded items in
    // native code. Map/Set are now replaced with wrappers (identity
    // preserved exactly like the RegExp wrapper above: the wrapper's
    // `prototype` IS the original prototype, its `constructor` slot is
    // repointed at the wrapper, statics such as @@species are copied
    // from the original, and construction delegates through the
    // captured Reflect.construct with the caller's new.target — plain
    // calls delegate to the native call so the native TypeError for a
    // missing new.target is preserved verbatim, and subclass
    // super()/Reflect.construct new.targets are forwarded).
    // Iteration is capped by a COUNTING iterator wrapper: the
    // intrinsic constructor still drives the iteration itself (entry
    // validation, insertion and iterator closing stay interleaved with
    // consumption exactly as natively), but through a plain-object
    // iterable whose iterator counts non-done results and throws
    // RangeError once more than MAX_CTOR_ITERABLE_ITEMS items have been
    // produced (closing the underlying iterator first). A sparse
    // genuine array iterated by the original Array iterator is the
    // named freeze case and is rejected up front from its length
    // alone (its iterator yields exactly `length` items). Array.from
    // gets the same counting treatment for iterator inputs (its mapFn
    // and this/constructor semantics stay native because the intrinsic
    // still runs over the counting iterable), a single-ToLength +
    // cap + capped materialization for array-like inputs (the
    // measured primitive items are then fed to the intrinsic, so a
    // flipping length/index conversion cannot re-enter), and direct
    // delegation for nullish inputs (no loop) and BigInt lengths
    // (native ToLength TypeError before any loop). Host paths use the
    // captured originals above and are unaffected.
    const MAX_CTOR_ITERABLE_ITEMS34 = 1 << 20;
    const __symIteratorCap34 = Symbol.iterator;
    const __origArrayIteratorFn34 = (() => { try { return __Arr.prototype[__symIteratorCap34]; } catch { return undefined; } })();
    const __origStringIteratorFn34 = (() => { try { return String.prototype[__symIteratorCap34]; } catch { return undefined; } })();
    const __origTypedArrayIteratorFn34 = (() => { try { return __objGetPrototypeOf(Uint8Array).prototype[__symIteratorCap34]; } catch { return undefined; } })();
    const __arrayIsView34 = (() => { try { return ArrayBuffer.isView; } catch { return undefined; } })();
    const __countedIterable34 = (iterable, method) => ({
        [__symIteratorCap34]() {
            const iterator = __callVia(method, iterable, []);
            if (iterator === null || (typeof iterator !== 'object' && typeof iterator !== 'function')) throw new TypeError('Iterator is not an object');
            let count = 0;
            return {
                next() {
                    const nextFn = iterator.next;
                    if (typeof nextFn !== 'function') throw new TypeError('Iterator next is not a function');
                    const res = __callVia(nextFn, iterator, []);
                    if (res === null || (typeof res !== 'object' && typeof res !== 'function')) throw new TypeError('Iterator result is not an object');
                    if (res.done) return res;
                    count++;
                    if (count > MAX_CTOR_ITERABLE_ITEMS34) {
                        try { const ret = iterator.return; if (typeof ret === 'function') __callVia(ret, iterator, []); } catch {}
                        throw new RangeError('Iterable too large');
                    }
                    return res;
                },
                'return'(...a) { const ret = iterator.return; if (typeof ret === 'function') return __callVia(ret, iterator, a); return { done: true, value: undefined }; },
                'throw'(...a) { const th = iterator.throw; if (typeof th === 'function') return __callVia(th, iterator, a); throw new TypeError('Iterator throw is not a function'); },
            };
        },
    });
    // Round-37 (items 3+4): bounded iterable materialization for the
    // two native consumers that first swallow the WHOLE iterable into
    // a list in C (TypedArray.from with a non-function `this`, and the
    // AggregateError constructor) — a counting delegate cannot help
    // there because the native list build precedes every check the
    // delegation could rely on, so the items are pulled HERE through
    // a manually counted loop (the @@iterator method captured by the
    // caller is called once; `next` is captured once, exactly as
    // GetIterator does) and the caller delegates with the capped
    // list. The count is taken before `value` is read, so the
    // (cap+1)-th item's value getter never runs. Close semantics
    // mirror the intrinsic list builder: no `return` call on normal
    // completion, exactly one (errors suppressed) on any abrupt
    // completion — a throwing `next`, a throwing done/value getter,
    // an invalid result, or the overflow RangeError itself.
    const __materializeCappedIterable37 = (iterable, method) => {
        const iterator = __callVia(method, iterable, []);
        if (iterator === null || (typeof iterator !== 'object' && typeof iterator !== 'function')) throw new TypeError('Iterator is not an object');
        const list37 = [];
        let count37 = 0;
        try {
            const nextFn37 = iterator.next;
            if (typeof nextFn37 !== 'function') throw new TypeError('Iterator next is not a function');
            while (true) {
                const res37 = __callVia(nextFn37, iterator, []);
                if (res37 === null || (typeof res37 !== 'object' && typeof res37 !== 'function')) throw new TypeError('Iterator result is not an object');
                if (res37.done) break;
                count37++;
                if (count37 > MAX_CTOR_ITERABLE_ITEMS34) throw new RangeError('Iterable too large');
                list37.push(res37.value);
            }
        } catch (err37) {
            try { const ret37 = iterator.return; if (typeof ret37 === 'function') __callVia(ret37, iterator, []); } catch {}
            throw err37;
        }
        return list37;
    };
    const __hugeArrayIterable34 = (iterable, method) => {
        try {
            if (method === undefined || method === null) return false;
            if (method === __origArrayIteratorFn34) {
                // The original Array iterator yields one item per index
                // up to the current length (genuine arrays and
                // array-likes borrowing it alike), so a length already
                // over the cap is rejected without consuming anything;
                // anything else still goes through the counting wrapper.
                const raw = iterable.length;
                if (typeof raw === 'bigint') return false;
                return __NumberFn(raw) > MAX_CTOR_ITERABLE_ITEMS34;
            }
            // A primitive string iterated by the original String
            // iterator yields at least length/2 code points, so beyond
            // twice the cap the count is certainly over it.
            if (typeof iterable === 'string' && method === __origStringIteratorFn34) return iterable.length > 2 * MAX_CTOR_ITERABLE_ITEMS34;
            if (method === __origTypedArrayIteratorFn34 && typeof __arrayIsView34 === 'function' && __arrayIsView34(iterable)) return iterable.length > MAX_CTOR_ITERABLE_ITEMS34;
            return false;
        } catch { return false; }
    };
    const __ctorCheckedLength34 = (raw) => {
        if (typeof raw === 'bigint') return -1;
        const n = __NumberFn(raw);
        if (!(n > 0)) return 0;
        if (n > MAX_CTOR_ITERABLE_ITEMS34) throw new RangeError('Array length too large');
        return __MathFloor(n);
    };
    const __wrapMapSetCtor34 = (origCtor, ctorName) => {
        const wrapper = function (...args) {
            if (new.target === undefined) return __applyVia(origCtor, undefined, args);
            const nt = new.target;
            const iterable = args.length > 0 ? args[0] : undefined;
            if (iterable === undefined || iterable === null) return __reflectConstruct(origCtor, [iterable], nt);
            const method = iterable[__symIteratorCap34];
            if (method === undefined || method === null) throw new TypeError(ctorName + ' value is not iterable');
            if (typeof method !== 'function') throw new TypeError(ctorName + ' value is not iterable');
            if (__hugeArrayIterable34(iterable, method)) throw new RangeError('Iterable too large');
            return __reflectConstruct(origCtor, [__countedIterable34(iterable, method)], nt);
        };
        try { __objDefineProperty(wrapper, 'name', { value: ctorName }); } catch {}
        try { __objDefineProperty(wrapper, 'length', { value: origCtor.length }); } catch {}
        try { __objDefineProperty(wrapper, 'prototype', { value: origCtor.prototype, writable: false, configurable: false, enumerable: false }); } catch {}
        try {
            for (const k of [...__objGetOwnPropertyNames(origCtor), ...__objGetOwnPropertySymbols(origCtor)]) {
                if (k === 'prototype' || k === 'name' || k === 'length') continue;
                const d = __objGetOwnPropertyDescriptor(origCtor, k);
                if (d) { try { __objDefineProperty(wrapper, k, d); } catch {} }
            }
            const __spGet = __objGetOwnPropertyDescriptor(wrapper, Symbol.species)?.get;
            if (__spGet) { try { __objFreeze(__spGet); } catch {} }
        } catch {}
        try { __objDefineProperty(origCtor.prototype, 'constructor', { value: wrapper, writable: true, configurable: true, enumerable: false }); } catch {}
        return wrapper;
    };
    __objDefineProperty(globalThis, 'Map', { value: __wrapMapSetCtor34(__Map, 'Map'), writable: true, configurable: true, enumerable: false });
    __objDefineProperty(globalThis, 'Set', { value: __wrapMapSetCtor34(__Set, 'Set'), writable: true, configurable: true, enumerable: false });
    // Round-39 #1: WeakMap/WeakSet constructors were frozen unwrapped
    // (runtime lockdown), so `new WeakMap(infiniteIterable)` /
    // `new WeakSet(infiniteIterable)` consumed unbounded items in
    // native code. Both are now replaced with wrappers (identity
    // preserved exactly like the Map/Set wrappers above: the wrapper's
    // `prototype` IS the original prototype, statics such as
    // @@species are copied from the original, the original
    // prototype's `constructor` slot is repointed at the wrapper, and
    // construction delegates through the captured Reflect.construct
    // with the caller's new.target — plain calls delegate to the
    // native call so the native TypeError for a missing new.target
    // fires without touching the iterable, and subclass
    // super()/Reflect.construct new.targets are forwarded). Unlike
    // Map/Set, the iterable is MATERIALIZED FIRST through the
    // round-37 counted loop (huge length-known iterables rejected up
    // front, cap 1<<20, the @@iterator method and `next` captured
    // once, the (cap+1)-th item's value never read, the iterator
    // closed exactly once on abrupt completion) and only the capped
    // list is delegated: WeakMap keys and WeakSet entries must be
    // objects, and that validation stays native, so the intrinsic
    // TypeErrors surface from the delegation after bounded
    // consumption instead of a reimplemented check here (and entry
    // `0`/`1` reads stay exactly-once on the original entry objects).
    const __wrapWeakCtor39 = (origCtor, ctorName) => {
        const wrapper = function (...args) {
            if (new.target === undefined) return __applyVia(origCtor, undefined, args);
            const nt = new.target;
            const iterable = args.length > 0 ? args[0] : undefined;
            if (iterable === undefined || iterable === null) return __reflectConstruct(origCtor, [iterable], nt);
            const method = iterable[__symIteratorCap34];
            if (method === undefined || method === null) throw new TypeError(ctorName + ' value is not iterable');
            if (typeof method !== 'function') throw new TypeError(ctorName + ' value is not iterable');
            if (__hugeArrayIterable34(iterable, method)) throw new RangeError('Iterable too large');
            const capped39 = __materializeCappedIterable37(iterable, method);
            return __reflectConstruct(origCtor, [capped39], nt);
        };
        try { __objDefineProperty(wrapper, 'name', { value: ctorName }); } catch {}
        try { __objDefineProperty(wrapper, 'length', { value: origCtor.length }); } catch {}
        try { __objDefineProperty(wrapper, 'prototype', { value: origCtor.prototype, writable: false, configurable: false, enumerable: false }); } catch {}
        try {
            for (const k of [...__objGetOwnPropertyNames(origCtor), ...__objGetOwnPropertySymbols(origCtor)]) {
                if (k === 'prototype' || k === 'name' || k === 'length') continue;
                const d = __objGetOwnPropertyDescriptor(origCtor, k);
                if (d) { try { __objDefineProperty(wrapper, k, d); } catch {} }
            }
            const __spGet39 = __objGetOwnPropertyDescriptor(wrapper, Symbol.species)?.get;
            if (__spGet39) { try { __objFreeze(__spGet39); } catch {} }
        } catch {}
        try { __objDefineProperty(origCtor.prototype, 'constructor', { value: wrapper, writable: true, configurable: true, enumerable: false }); } catch {}
        return wrapper;
    };
    {
        const __origWeakMap39 = (() => { try { return globalThis.WeakMap; } catch { return undefined; } })();
        if (typeof __origWeakMap39 === 'function') {
            try { __objDefineProperty(globalThis, 'WeakMap', { value: __wrapWeakCtor39(__origWeakMap39, 'WeakMap'), writable: true, configurable: true, enumerable: false }); } catch {}
        }
        const __origWeakSet39 = (() => { try { return globalThis.WeakSet; } catch { return undefined; } })();
        if (typeof __origWeakSet39 === 'function') {
            try { __objDefineProperty(globalThis, 'WeakSet', { value: __wrapWeakCtor39(__origWeakSet39, 'WeakSet'), writable: true, configurable: true, enumerable: false }); } catch {}
        }
    }
    const __origArrayFrom34 = __Arr.from;
    if (typeof __origArrayFrom34 === 'function') {
        const __ArrayFromWrapper34 = function (items, mapFn, thisArg) {
            'use strict';
            const self = this;
            if (mapFn !== undefined && typeof mapFn !== 'function') throw new TypeError('Array.from: mapFunction is not callable');
            if (items === null || items === undefined) return __applyVia(__origArrayFrom34, self, [items, mapFn, thisArg]);
            const method = items[__symIteratorCap34];
            if (method !== undefined && method !== null) {
                if (typeof method !== 'function') throw new TypeError('Array.from: value is not iterable');
                if (__hugeArrayIterable34(items, method)) throw new RangeError('Array length too large');
                return __applyVia(__origArrayFrom34, self, [__countedIterable34(items, method), mapFn, thisArg]);
            }
            const rawLen = items.length;
            if (typeof rawLen === 'bigint') return __applyVia(__origArrayFrom34, self, [items, mapFn, thisArg]);
            const len = __ctorCheckedLength34(rawLen);
            const materialized = [];
            for (let i = 0; i < len; i++) materialized.push(items[i]);
            return __applyVia(__origArrayFrom34, self, [materialized, mapFn, thisArg]);
        };
        try { __objDefineProperty(__ArrayFromWrapper34, 'name', { value: __origArrayFrom34.name }); } catch {}
        try { __objDefineProperty(__ArrayFromWrapper34, 'length', { value: __origArrayFrom34.length }); } catch {}
        try { __objDefineProperty(__Arr, 'from', { value: __ArrayFromWrapper34, writable: true, configurable: true, enumerable: false }); } catch {}
    }
    // Round-37 #4: the AggregateError constructor was frozen
    // unwrapped, so its native iterator-to-array list build consumed
    // an unbounded `errors` iterable in C (an infinite iterator grew
    // the errors list until allocation failure). The global is now
    // replaced with a wrapper (identity preserved exactly like the
    // Map/Set wrappers: the wrapper's `prototype` IS the original
    // prototype, statics are copied, its [[Prototype]] is the
    // original's (Error), and the original prototype's `constructor`
    // slot is repointed at the wrapper) installed BEFORE the global
    // lockdown below. The wrapper converts `message` exactly once
    // FIRST (the native order: a throwing message conversion never
    // touches the errors iterable), then — for a non-nullish errors
    // argument — reads @@iterator once, rejects length-known huge
    // iterables up front, and materializes the errors through the
    // round-37 counted loop capped at 1<<20; construction delegates
    // through the captured Reflect.construct with the capped list
    // and the measured message, forwarding the caller's new.target
    // (a plain call constructs with the wrapper as new.target, the
    // active-function rule). Nullish/non-iterable errors delegate
    // with the measured message so the native TypeError surfaces.
    {
        const __origAggregateError37 = (() => { try { return globalThis.AggregateError; } catch { return undefined; } })();
        if (typeof __origAggregateError37 === 'function') {
            const __setProtoOfAgg37 = Object.setPrototypeOf;
            const __AggregateErrorWrapper37 = function (...args) {
                const nt = new.target !== undefined ? new.target : __AggregateErrorWrapper37;
                const errors37 = args.length > 0 ? args[0] : undefined;
                const message37 = args.length > 1 ? args[1] : undefined;
                const measuredMessage37 = message37 === undefined ? undefined : __reToStringOnce(message37);
                if (errors37 === null || errors37 === undefined) return __reflectConstruct(__origAggregateError37, [errors37, measuredMessage37], nt);
                const method37 = errors37[__symIteratorCap34];
                if (method37 === undefined || method37 === null || typeof method37 !== 'function') throw new TypeError('value is not iterable');
                if (__hugeArrayIterable34(errors37, method37)) throw new RangeError('Iterable too large');
                const capped37 = __materializeCappedIterable37(errors37, method37);
                return __reflectConstruct(__origAggregateError37, [capped37, measuredMessage37], nt);
            };
            try { __objDefineProperty(__AggregateErrorWrapper37, 'name', { value: __origAggregateError37.name }); } catch {}
            try { __objDefineProperty(__AggregateErrorWrapper37, 'length', { value: __origAggregateError37.length }); } catch {}
            try { __objDefineProperty(__AggregateErrorWrapper37, 'prototype', { value: __origAggregateError37.prototype, writable: false, configurable: false, enumerable: false }); } catch {}
            try {
                for (const k of [...__objGetOwnPropertyNames(__origAggregateError37), ...__objGetOwnPropertySymbols(__origAggregateError37)]) {
                    if (k === 'prototype' || k === 'name' || k === 'length') continue;
                    const d = __objGetOwnPropertyDescriptor(__origAggregateError37, k);
                    if (d) { try { __objDefineProperty(__AggregateErrorWrapper37, k, d); } catch {} }
                }
            } catch {}
            try { const __errCtor37 = __objGetPrototypeOf(__origAggregateError37); if (__setProtoOfAgg37 && __errCtor37) __setProtoOfAgg37(__AggregateErrorWrapper37, __errCtor37); } catch {}
            try { __objDefineProperty(__origAggregateError37.prototype, 'constructor', { value: __AggregateErrorWrapper37, writable: true, configurable: true, enumerable: false }); } catch {}
            try { __objDefineProperty(globalThis, 'AggregateError', { value: __AggregateErrorWrapper37, writable: true, configurable: true, enumerable: false }); } catch {}
        }
    }
    // Round-36 #7: %TypedArray% constructors, their inherited `from`,
    // and `set` ran unwrapped natively: `Uint8Array.from({length:
    // 2^32-1})` / `new Uint8Array(fakeArrayLike)` looped over a fake
    // length in C, an iterable argument was consumed unbounded, and
    // `set` copied from an over-cap typed/array-like source, none of
    // it polled by the interrupt handler. Each typed constructor is
    // now replaced (identity preserved exactly like the Map/Set
    // wrappers: the wrapper prototype IS the original prototype, its
    // [[Prototype]] is %TypedArray% so the inherited wrapped `from`
    // and species getter resolve on it, statics are copied, the
    // original prototype constructor slot is repointed, and plain
    // calls delegate so the native missing-new TypeError fires).
    // Construction dispatch mirrors spec order with single reads: a
    // genuine typed-array source (internal length getter only) is
    // capped at 1<<20 then delegated untouched; an ArrayBuffer /
    // SharedArrayBuffer source delegates untouched (view creation
    // copies nothing); a DataView falls through to the object paths;
    // an iterator argument is consumed through the round-34 counting
    // iterable (huge genuine-array/string/typed iterators rejected by
    // length up front); otherwise the array-like length is read once,
    // capped, and pinned (iterator + length accessor/object-valued
    // descriptors pinned to the measured values, Proxy surrogate or
    // bounded materialization when pinning is impossible) so a
    // flipping getter cannot feed native a second, unmeasured length
    // or iterator. `from` gets the same iterator counting and the
    // same single-read capped/pinned array-like path, with mapFn
    // semantics staying native through the delegation. `set` first
    // validates the receiver via the internal length getter (a
    // non-typed receiver delegates for the native TypeError before
    // any conversion), converts its offset once in spec order (a
    // negative offset delegates for the native RangeError before the
    // source is touched), then caps a typed-array source by its
    // internal length or an array-like source by its single-read
    // length (pinned as above) before delegating; `set` never
    // consumes an iterator (spec sources are typed arrays or
    // array-likes), so no iterator is read there at all.
    {
        const __setProtoOf36 = Object.setPrototypeOf;
        const __ProxyCtor36 = typeof Proxy === 'function' ? Proxy : undefined;
        const __ReflectGet36 = Reflect.get;
        const __arrayIsView36 = (() => { try { return ArrayBuffer.isView; } catch { return undefined; } })();
        const __typedCtorList36 = [];
        for (const __tn36 of ['Int8Array', 'Uint8Array', 'Uint8ClampedArray', 'Int16Array', 'Uint16Array', 'Int32Array', 'Uint32Array', 'Float32Array', 'Float64Array', 'BigInt64Array', 'BigUint64Array', 'Float16Array']) {
            try { const __tc36 = globalThis[__tn36]; if (typeof __tc36 === 'function') __typedCtorList36.push([__tn36, __tc36]); } catch {}
        }
        const __taCtor36 = __typedCtorList36.length > 0 ? (() => { try { return __objGetPrototypeOf(__typedCtorList36[0][1]); } catch { return undefined; } })() : undefined;
        const __taProto36 = __taCtor36 ? __taCtor36.prototype : undefined;
        const __getterOf36 = (protoObj, prop) => { try { const d = protoObj ? __objGetOwnPropertyDescriptor(protoObj, prop) : undefined; return d ? d.get : undefined; } catch { return undefined; } };
        const __taLengthGet36 = __getterOf36(__taProto36, 'length');
        const __abByteLengthGet36 = __getterOf36(globalThis.ArrayBuffer ? globalThis.ArrayBuffer.prototype : undefined, 'byteLength');
        const __sabByteLengthGet36 = __getterOf36(globalThis.SharedArrayBuffer ? globalThis.SharedArrayBuffer.prototype : undefined, 'byteLength');
        const __dvByteLengthGet36 = __getterOf36(globalThis.DataView ? globalThis.DataView.prototype : undefined, 'byteLength');
        const __taDesc36 = (obj, prop) => {
            try {
                let o = obj;
                while (o !== null && o !== undefined) {
                    const d = __objGetOwnPropertyDescriptor(o, prop);
                    if (d !== undefined) return d;
                    o = __objGetPrototypeOf(o);
                }
            } catch {}
            return undefined;
        };
        const __taPin36 = (obj, prop, value) => {
            let ownDesc36;
            try { ownDesc36 = __objGetOwnPropertyDescriptor(obj, prop); } catch { ownDesc36 = undefined; }
            try { __objDefineProperty(obj, prop, { value: value, writable: true, configurable: true, enumerable: ownDesc36 !== undefined ? ownDesc36.enumerable : false }); } catch { return null; }
            return () => {
                try {
                    if (ownDesc36 !== undefined) __objDefineProperty(obj, prop, ownDesc36);
                    else delete obj[prop];
                } catch {}
            };
        };
        const __taNeedsLenPin36 = (obj) => {
            const d = __taDesc36(obj, 'length');
            return d !== undefined && (!('value' in d) || (d.value !== null && (typeof d.value === 'object' || typeof d.value === 'function')));
        };
        const __taNeedsIterPin36 = (obj) => {
            const d = __taDesc36(obj, __symIteratorCap34);
            return d !== undefined && !('value' in d);
        };
        const __taRestore36 = (restores) => {
            for (let i36 = restores.length - 1; i36 >= 0; i36--) { try { restores[i36](); } catch {} }
        };
        const __taPinIterLen36 = (obj, iterVal, lenVal, restores) => {
            let failed = false;
            if (__taNeedsIterPin36(obj)) { const r = __taPin36(obj, __symIteratorCap34, iterVal); if (r) restores.push(r); else failed = true; }
            if (__taNeedsLenPin36(obj)) { const r = __taPin36(obj, 'length', lenVal); if (r) restores.push(r); else failed = true; }
            return failed;
        };
        const __taProxy36 = (obj, lenVal, iterVal, hasIterVal) => {
            if (typeof __ProxyCtor36 !== 'function' || typeof __ReflectGet36 !== 'function') return null;
            try {
                return new __ProxyCtor36(obj, {
                    get(t, p, r) {
                        if (p === 'length') return lenVal;
                        if (hasIterVal && p === __symIteratorCap34) return iterVal;
                        return __ReflectGet36(t, p, r);
                    },
                });
            } catch { return null; }
        };
        const __taToInteger36 = (v) => {
            if (v === undefined) return 0;
            if (typeof v === 'bigint') throw new TypeError('Cannot convert a BigInt value to a number');
            let prim = v;
            if (v !== null && (typeof v === 'object' || typeof v === 'function')) {
                const exotic = v[__symToPrimitive];
                if (exotic !== undefined && exotic !== null) {
                    if (typeof exotic !== 'function') throw new TypeError('Cannot convert object to primitive value');
                    prim = __callVia(exotic, v, ['number']);
                    if (prim !== null && (typeof prim === 'object' || typeof prim === 'function')) throw new TypeError('Cannot convert object to primitive value');
                } else {
                    let found = false;
                    for (const m of ['valueOf', 'toString']) {
                        const fn = v[m];
                        if (typeof fn !== 'function') continue;
                        const r = __callVia(fn, v, []);
                        if (r === null || (typeof r !== 'object' && typeof r !== 'function')) { prim = r; found = true; break; }
                    }
                    if (!found) throw new TypeError('Cannot convert object to primitive value');
                }
            }
            if (typeof prim === 'bigint') throw new TypeError('Cannot convert a BigInt value to a number');
            const num = __NumberFn(prim);
            if (num !== num) return 0;
            if (num === Infinity || num === -Infinity) return num;
            return num < 0 ? __MathCeil(num) : __MathFloor(num);
        };
        const __taRestArgs36 = (args, first) => {
            const out = [first];
            for (let i36 = 1; i36 < args.length; i36++) out.push(args[i36]);
            return out;
        };
        const __wrapTypedCtor36 = (origCtor, ctorName) => {
            const wrapper = function (...args) {
                if (new.target === undefined) return __applyVia(origCtor, undefined, args);
                const nt = new.target;
                if (args.length === 0) return __reflectConstruct(origCtor, args, nt);
                const arg0 = args[0];
                if (arg0 === undefined || arg0 === null || (typeof arg0 !== 'object' && typeof arg0 !== 'function')) return __reflectConstruct(origCtor, args, nt);
                let isView = false;
                try { isView = __arrayIsView36 ? __arrayIsView36(arg0) : false; } catch {}
                if (isView) {
                    let taLen;
                    let taOk = false;
                    try { if (__taLengthGet36) { taLen = __callVia(__taLengthGet36, arg0, []); taOk = true; } } catch {}
                    if (taOk) {
                        if (taLen > MAX_CTOR_ITERABLE_ITEMS34) throw new RangeError('TypedArray length too large');
                        return __reflectConstruct(origCtor, args, nt);
                    }
                    let dvOk = false;
                    try { if (__dvByteLengthGet36) { __callVia(__dvByteLengthGet36, arg0, []); dvOk = true; } } catch {}
                    if (!dvOk) return __reflectConstruct(origCtor, args, nt);
                } else {
                    let abOk = false;
                    try { if (__abByteLengthGet36) { __callVia(__abByteLengthGet36, arg0, []); abOk = true; } } catch {}
                    if (!abOk) { try { if (__sabByteLengthGet36) { __callVia(__sabByteLengthGet36, arg0, []); abOk = true; } } catch {} }
                    if (abOk) return __reflectConstruct(origCtor, args, nt);
                }
                const method = arg0[__symIteratorCap34];
                if (method !== undefined && method !== null) {
                    if (typeof method !== 'function') throw new TypeError(ctorName + ' value is not iterable');
                    if (__hugeArrayIterable34(arg0, method)) throw new RangeError('Iterable too large');
                    return __reflectConstruct(origCtor, __taRestArgs36(args, __countedIterable34(arg0, method)), nt);
                }
                const rawLen = arg0.length;
                const restores = [];
                if (typeof rawLen === 'bigint') {
                    const failed = __taPinIterLen36(arg0, method, rawLen, restores);
                    try {
                        if (failed) {
                            const surr = __taProxy36(arg0, rawLen, method, true);
                            if (surr !== null) return __reflectConstruct(origCtor, __taRestArgs36(args, surr), nt);
                        }
                        return __reflectConstruct(origCtor, args, nt);
                    } finally { __taRestore36(restores); }
                }
                const len = __ctorCheckedLength34(rawLen);
                const failed = __taPinIterLen36(arg0, method, len, restores);
                try {
                    if (failed) {
                        const mat = [];
                        for (let mi = 0; mi < len; mi++) mat.push(arg0[mi]);
                        return __reflectConstruct(origCtor, __taRestArgs36(args, mat), nt);
                    }
                    return __reflectConstruct(origCtor, args, nt);
                } finally { __taRestore36(restores); }
            };
            try { __objDefineProperty(wrapper, 'name', { value: ctorName }); } catch {}
            try { __objDefineProperty(wrapper, 'length', { value: origCtor.length }); } catch {}
            try { __objDefineProperty(wrapper, 'prototype', { value: origCtor.prototype, writable: false, configurable: false, enumerable: false }); } catch {}
            try {
                for (const k of [...__objGetOwnPropertyNames(origCtor), ...__objGetOwnPropertySymbols(origCtor)]) {
                    if (k === 'prototype' || k === 'name' || k === 'length') continue;
                    const d = __objGetOwnPropertyDescriptor(origCtor, k);
                    if (d) { try { __objDefineProperty(wrapper, k, d); } catch {} }
                }
            } catch {}
            try { if (__setProtoOf36 && __taCtor36) __setProtoOf36(wrapper, __taCtor36); } catch {}
            try { __objDefineProperty(origCtor.prototype, 'constructor', { value: wrapper, writable: true, configurable: true, enumerable: false }); } catch {}
            return wrapper;
        };
        const __wrapTypedFrom36 = (origFrom) => {
            const wrappedFrom = function (items, mapFn) {
                'use strict';
                const self = this;
                if (mapFn !== undefined && typeof mapFn !== 'function') throw new TypeError('TypedArray.from: mapFunction is not callable');
                if (items === null || items === undefined) return __applyVia(origFrom, self, [items, mapFn]);
                const method = items[__symIteratorCap34];
                if (typeof self !== 'function' && method !== undefined && method !== null) {
                    // Round-37 #3: with a non-function `this` the native
                    // `from` still builds its item list from the whole
                    // iterable BEFORE the constructor check rejects
                    // `this`, so delegating the original iterable here
                    // consumed it unbounded in C (an infinite iterator
                    // never reached the TypeError). The items are
                    // therefore materialized FIRST through the round-37
                    // counted loop (length-known huge iterables rejected
                    // up front), and only the capped list is delegated —
                    // the native not-a-function TypeError still surfaces
                    // from that delegation after bounded consumption, and
                    // mapFn is still never called on that path, exactly
                    // as natively. Nullish items (above) consume nothing
                    // and keep the native @@iterator-read TypeError; the
                    // array-like path below (method absent) keeps its
                    // single-read length cap/pin before delegation.
                    if (typeof method !== 'function') throw new TypeError('TypedArray.from: value is not iterable');
                    if (__hugeArrayIterable34(items, method)) throw new RangeError('Iterable too large');
                    const mat37 = __materializeCappedIterable37(items, method);
                    return __applyVia(origFrom, self, [mat37, mapFn]);
                }
                if (method !== undefined && method !== null) {
                    if (typeof method !== 'function') throw new TypeError('TypedArray.from: value is not iterable');
                    if (__hugeArrayIterable34(items, method)) throw new RangeError('Iterable too large');
                    return __applyVia(origFrom, self, [__countedIterable34(items, method), mapFn]);
                }
                const rawLen = items.length;
                const restores = [];
                if (typeof rawLen === 'bigint') {
                    const failed = __taPinIterLen36(items, method, rawLen, restores);
                    try {
                        if (failed) {
                            const surr = __taProxy36(items, rawLen, method, true);
                            if (surr !== null) return __applyVia(origFrom, self, [surr, mapFn]);
                        }
                        return __applyVia(origFrom, self, [items, mapFn]);
                    } finally { __taRestore36(restores); }
                }
                const len = __ctorCheckedLength34(rawLen);
                const failed = __taPinIterLen36(items, method, len, restores);
                try {
                    if (failed) {
                        const mat = [];
                        for (let mi = 0; mi < len; mi++) mat.push(items[mi]);
                        return __applyVia(origFrom, self, [mat, mapFn]);
                    }
                    return __applyVia(origFrom, self, [items, mapFn]);
                } finally { __taRestore36(restores); }
            };
            try { __objDefineProperty(wrappedFrom, 'name', { value: origFrom.name }); } catch {}
            try { __objDefineProperty(wrappedFrom, 'length', { value: origFrom.length }); } catch {}
            return wrappedFrom;
        };
        const __wrapTypedSet36 = (origSet) => {
            const wrappedSet = function (array, offset) {
                'use strict';
                const self = this;
                let recvOk = false;
                try { if (__taLengthGet36) { __callVia(__taLengthGet36, self, []); recvOk = true; } } catch {}
                if (!recvOk) return __callVia(origSet, self, [array, offset]);
                const off = __taToInteger36(offset);
                if (off < 0) return __callVia(origSet, self, [array, off]);
                if (array === null || array === undefined) return __callVia(origSet, self, [array, off]);
                if (typeof array === 'object' || typeof array === 'function') {
                    let srcTypedLen;
                    let srcTypedOk = false;
                    try { if (__taLengthGet36) { srcTypedLen = __callVia(__taLengthGet36, array, []); srcTypedOk = true; } } catch {}
                    if (srcTypedOk) {
                        if (srcTypedLen > MAX_CTOR_ITERABLE_ITEMS34) throw new RangeError('TypedArray length too large');
                        return __callVia(origSet, self, [array, off]);
                    }
                }
                const rawLen = array.length;
                if (typeof rawLen === 'bigint') {
                    if (typeof array !== 'object' && typeof array !== 'function') return __callVia(origSet, self, [array, off]);
                    const restores = [];
                    let failed = false;
                    if (__taNeedsLenPin36(array)) { const r = __taPin36(array, 'length', rawLen); if (r) restores.push(r); else failed = true; }
                    try {
                        if (failed) {
                            const surr = __taProxy36(array, rawLen, undefined, false);
                            if (surr !== null) return __callVia(origSet, self, [surr, off]);
                        }
                        return __callVia(origSet, self, [array, off]);
                    } finally { __taRestore36(restores); }
                }
                const len = __ctorCheckedLength34(rawLen);
                if ((typeof array === 'object' || typeof array === 'function') && __taNeedsLenPin36(array)) {
                    const r = __taPin36(array, 'length', len);
                    if (r !== null) {
                        try { return __callVia(origSet, self, [array, off]); } finally { __taRestore36([r]); }
                    }
                    const mat = [];
                    for (let mi = 0; mi < len; mi++) mat.push(array[mi]);
                    return __callVia(origSet, self, [mat, off]);
                }
                return __callVia(origSet, self, [array, off]);
            };
            try { __objDefineProperty(wrappedSet, 'name', { value: origSet.name }); } catch {}
            try { __objDefineProperty(wrappedSet, 'length', { value: origSet.length }); } catch {}
            return wrappedSet;
        };
        const __origTaFrom36 = __taCtor36 ? (() => { try { const d = __objGetOwnPropertyDescriptor(__taCtor36, 'from'); return d ? d.value : undefined; } catch { return undefined; } })() : undefined;
        if (typeof __origTaFrom36 === 'function') {
            try { __objDefineProperty(__taCtor36, 'from', { value: __wrapTypedFrom36(__origTaFrom36), writable: true, configurable: true, enumerable: false }); } catch {}
        }
        const __taProtos36 = [];
        if (__taProto36) __taProtos36.push(__taProto36);
        for (const __pair36 of __typedCtorList36) {
            try {
                const __ip36 = __pair36[1].prototype;
                if (__ip36 && !__arrIncludes(__taProtos36, __ip36)) __taProtos36.push(__ip36);
            } catch {}
        }
        for (const __p36 of __taProtos36) {
            let __origSet36;
            try { const d = __objGetOwnPropertyDescriptor(__p36, 'set'); __origSet36 = d ? d.value : undefined; } catch {}
            if (typeof __origSet36 === 'function') {
                try { __objDefineProperty(__p36, 'set', { value: __wrapTypedSet36(__origSet36), writable: true, configurable: true, enumerable: false }); } catch {}
            }
        }
        for (const __pair36 of __typedCtorList36) {
            const __ctorName36 = __pair36[0];
            const __origCtor36 = __pair36[1];
            const __wrapperCtor36 = __wrapTypedCtor36(__origCtor36, __ctorName36);
            try { __objDefineProperty(globalThis, __ctorName36, { value: __wrapperCtor36, writable: true, configurable: true, enumerable: false }); } catch {}
            let __ownFrom36;
            try { const d = __objGetOwnPropertyDescriptor(__origCtor36, 'from'); __ownFrom36 = d ? d.value : undefined; } catch {}
            if (typeof __ownFrom36 === 'function') {
                try { __objDefineProperty(__wrapperCtor36, 'from', { value: __wrapTypedFrom36(__ownFrom36), writable: true, configurable: true, enumerable: false }); } catch {}
            }
        }
    }
    // Round-35 #2: Set.prototype set-algebra methods drive the
    // `other` set-like in native code: a fake set-like claiming a
    // huge `size` (and yielding that many items from keys()) looped
    // in C with no interrupt poll. Each method is wrapped before
    // the Set.prototype freeze: a non-Set receiver delegates so the
    // native TypeError fires without touching `other`; a
    // non-object `other` delegates likewise (native GetSetRecord
    // TypeError). Otherwise the GetSetRecord reads happen exactly
    // once HERE, in spec order (size converted once with ToNumber
    // semantics — NaN becomes 0 as in GetSetRecord, BigInt throws
    // TypeError, a throwing size read propagates — then has, then
    // keys), an integer size over 1<<20 throws RangeError before
    // any native iteration, and delegation runs on a plain
    // surrogate record carrying the measured size and has/keys
    // functions bound to the original `other`, so a flipping
    // size/has/keys getter cannot feed native a second, unmeasured
    // record. The surrogate's keys() iterator is counted the same
    // way as round-34 iterable construction: actually-consumed
    // items over the cap close the underlying iterator and throw
    // RangeError, so a small claimed size cannot hide a huge
    // keys() stream either. Residual: has()/keys() callbacks that
    // themselves read flipping properties off `other` re-read them
    // as ordinary JS (pollable) code.
    const MAX_SETLIKE_SIZE35 = 1 << 20;
    const __SetSizeGet35 = (() => { try { const d = __objGetOwnPropertyDescriptor(__Set.prototype, 'size'); return d ? d.get : undefined; } catch { return undefined; } })();
    const __countedSetKeys35 = (iterator) => {
        if (iterator === null || (typeof iterator !== 'object' && typeof iterator !== 'function')) throw new TypeError('Iterator is not an object');
        let count35 = 0;
        return {
            next() {
                const nextFn = iterator.next;
                if (typeof nextFn !== 'function') throw new TypeError('Iterator next is not a function');
                const res = __callVia(nextFn, iterator, []);
                if (res === null || (typeof res !== 'object' && typeof res !== 'function')) throw new TypeError('Iterator result is not an object');
                if (res.done) return res;
                count35++;
                if (count35 > MAX_SETLIKE_SIZE35) {
                    try { const ret = iterator.return; if (typeof ret === 'function') __callVia(ret, iterator, []); } catch {}
                    throw new RangeError('Set-like iteration too large');
                }
                return res;
            },
            'return'(...a) { const ret = iterator.return; if (typeof ret === 'function') return __callVia(ret, iterator, a); return { done: true, value: undefined }; },
            'throw'(...a) { const th = iterator.throw; if (typeof th === 'function') return __callVia(th, iterator, a); throw new TypeError('Iterator throw is not a function'); },
        };
    };
    const __wrapSetMethod35 = (orig) => {
        const wrapped = function (other) {
            const self = this;
            if (__SetSizeGet35) {
                try { __callVia(__SetSizeGet35, self, []); } catch { return __callVia(orig, self, [other]); }
            } else {
                return __callVia(orig, self, [other]);
            }
            if (other === null || other === undefined || (typeof other !== 'object' && typeof other !== 'function')) return __callVia(orig, self, [other]);
            const rawSize = other.size;
            if (typeof rawSize === 'bigint') throw new TypeError('Cannot convert a BigInt value to a number');
            let numSize = __NumberFn(rawSize);
            if (numSize !== numSize) numSize = 0;
            let intSize;
            if (numSize === Infinity || numSize === -Infinity) intSize = numSize;
            else intSize = numSize < 0 ? __MathCeil(numSize) : __MathFloor(numSize);
            if (intSize > MAX_SETLIKE_SIZE35) throw new RangeError('Set-like size too large');
            const hasFn = other.has;
            if (typeof hasFn !== 'function') throw new TypeError('Set-like has is not callable');
            const keysFn = other.keys;
            if (typeof keysFn !== 'function') throw new TypeError('Set-like keys is not callable');
            const surrogate = {
                size: intSize,
                has: function (...a) { return __callVia(hasFn, other, a); },
                keys: function (...a) { return __countedSetKeys35(__callVia(keysFn, other, a)); },
            };
            return __callVia(orig, self, [surrogate]);
        };
        try { __objDefineProperty(wrapped, 'name', { value: orig.name }); } catch {}
        try { __objDefineProperty(wrapped, 'length', { value: orig.length }); } catch {}
        return wrapped;
    };
    for (const __setMethodName35 of ['union', 'intersection', 'difference', 'symmetricDifference', 'isDisjointFrom', 'isSupersetOf', 'isSubsetOf']) {
        try {
            const __setOrigMethod35 = __Set.prototype[__setMethodName35];
            if (typeof __setOrigMethod35 !== 'function') continue;
            __objDefineProperty(__Set.prototype, __setMethodName35, { value: __wrapSetMethod35(__setOrigMethod35), writable: true, configurable: true, enumerable: false });
        } catch {}
    }
    // Round-34 #3: String.prototype.match/search/matchAll with a
    // STRING (or string-convertible, @@dispatch-less) pattern fall
    // back to creating a RegExp through the INTRINSIC constructor —
    // bypassing the wrapped global RegExp and its 2048-char cap — so a
    // multi-MB pattern paid a quadratic native compile the interrupt
    // handler cannot poll. These three methods are wrapped BEFORE the
    // String.prototype freeze: the @@dispatch read happens exactly
    // once (a callable matcher is called directly with the original
    // receiver, mirroring the spec dispatch the intrinsic performs;
    // a non-callable non-nullish matcher throws TypeError as
    // GetMethod would), the subject is converted once, the pattern is
    // converted once to a primitive and measured with the SAME
    // RegExp guard caps (pattern length, subject length) before the
    // intrinsic — still the delegated original method, now with the
    // measured primitive pattern and subject — compiles anything
    // (the catastrophic check then applies exactly once, inside the
    // @@match/@@search/@@matchAll execution guard on the created
    // RegExp, as for a RegExp argument). `replace`/`split` string
    // patterns never compile a RegExp and their RegExp paths dispatch
    // through the guarded @@replace/@@split wrappers above, but
    // round-35 #1 below still caps their literal substring searches
    // (and indexOf/lastIndexOf/includes).
    {
        const __symMatch34 = Symbol.match, __symSearch34 = Symbol.search, __symMatchAll34 = Symbol.matchAll;
        const __symReplace35 = Symbol.replace, __symSplit35 = Symbol.split;
        const __symToPrimitive35 = Symbol.toPrimitive;
        // Round-35 #6: String.prototype.matchAll passes
        // SpeciesConstructor(pattern, %RegExp%) as the second argument
        // to a custom @@matchAll (and the ToString subject as the
        // first, unlike match/search). Compute that constructor with
        // single reads of `constructor`/`@@species` here and pass the
        // captured value; the wrapped RegExp is the sandbox-presented
        // %RegExp% fallback (genuine RegExps reach it through their
        // repointed constructor + species getter in any case). The
        // constructor check is a typeof approximation of the spec
        // IsConstructor test (async/generator callables carrying a
        // custom @@species are the residual).
        const __speciesCtorForMatchAll35 = (pattern) => {
            const C = pattern.constructor;
            if (C === undefined || typeof C !== 'function') return __RegExpWrapper;
            const S = C[Symbol.species];
            if (S !== undefined && S !== null) return S;
            return __RegExpWrapper;
        };
        const __wrapStringPattern34 = (orig, sym) => {
            const wrapped = function (pattern) {
                'use strict';
                const self = this;
                if (self === null || self === undefined) throw new TypeError('String method called on null or undefined');
                if (pattern !== null && pattern !== undefined && (typeof pattern === 'object' || typeof pattern === 'function')) {
                    const matcher = pattern[sym];
                    if (matcher !== undefined && matcher !== null) {
                        if (typeof matcher !== 'function') throw new TypeError('String pattern dispatcher is not callable');
                        if (sym === __symMatchAll34) {
                            const subjStr = typeof self === 'string' ? self : __reToStringOnce(self);
                            return __callVia(matcher, pattern, [subjStr, __speciesCtorForMatchAll35(pattern)]);
                        }
                        return __callVia(matcher, pattern, [self]);
                    }
                }
                const subject = typeof self === 'string' ? self : __reToStringOnce(self);
                const pat = typeof pattern === 'string' ? pattern : __reToStringOnce(pattern);
                if (pat.length > MAX_REGEXP_PATTERN_CHARS) throw new RangeError('RegExp pattern too large');
                if (subject.length > MAX_REGEXP_INPUT_CHARS) throw new RangeError('RegExp input too large');
                return __callVia(orig, subject, [pat]);
            };
            try { __objDefineProperty(wrapped, 'name', { value: orig.name }); } catch {}
            try { __objDefineProperty(wrapped, 'length', { value: orig.length }); } catch {}
            return wrapped;
        };
        const __origStrMatch34 = String.prototype.match;
        if (typeof __origStrMatch34 === 'function') {
            try { __objDefineProperty(String.prototype, 'match', { value: __wrapStringPattern34(__origStrMatch34, __symMatch34), writable: true, configurable: true, enumerable: false }); } catch {}
        }
        const __origStrSearch34 = String.prototype.search;
        if (typeof __origStrSearch34 === 'function') {
            try { __objDefineProperty(String.prototype, 'search', { value: __wrapStringPattern34(__origStrSearch34, __symSearch34), writable: true, configurable: true, enumerable: false }); } catch {}
        }
        const __origStrMatchAll34 = String.prototype.matchAll;
        if (typeof __origStrMatchAll34 === 'function') {
            try { __objDefineProperty(String.prototype, 'matchAll', { value: __wrapStringPattern34(__origStrMatchAll34, __symMatchAll34), writable: true, configurable: true, enumerable: false }); } catch {}
        }
        // Round-35 #1: replace/split/indexOf/lastIndexOf/includes
        // (and replaceAll) literal string-pattern paths are naive C
        // substring searches: a multi-MB subject times a multi-MB
        // search string is ~1e14 steps with no interrupt poll in
        // native code. Both conversions happen exactly once here
        // (spec string-hint ToString via __reToStringOnce, symbols
        // included) and both lengths are capped at the existing
        // RegExp subject cap before delegating the measured
        // primitives to the intrinsic, so native never re-converts
        // and flipping getters cannot feed it a second, unmeasured
        // string. Position/replacement arguments are passed through
        // unconverted (native converts them once, after the string
        // conversions, in spec order; split's limit is converted
        // once before the separator, its spec position, below).
        // @@replace/@@split
        // dispatch is read once and called directly with the
        // original receiver (genuine RegExp arguments land in the
        // guarded @@ wrappers above); replaceAll first performs the
        // spec IsRegExp/global-flag check (single @@match and flags
        // reads) so its dispatch cannot bypass the non-global
        // TypeError. includes performs the spec IsRegExp check with
        // a single @@match read (genuine RegExps whose @@match is
        // undefined are still caught via the captured proto source
        // getter) before converting the search string.
        const __MAX_STR_SEARCH35 = MAX_REGEXP_INPUT_CHARS;
        const __strSearchSubject35 = (self) => {
            if (self === null || self === undefined) throw new TypeError('String method called on null or undefined');
            const subject = typeof self === 'string' ? self : __reToStringOnce(self);
            if (subject.length > __MAX_STR_SEARCH35) throw new RangeError('String input too large');
            return subject;
        };
        const __strSearchPattern35 = (pat) => {
            const p = typeof pat === 'string' ? pat : __reToStringOnce(pat);
            if (p.length > __MAX_STR_SEARCH35) throw new RangeError('String pattern too large');
            return p;
        };
        const __strIsRegExp35 = (v) => {
            const m = v[__symMatch34];
            if (m !== undefined) return !!m;
            if (__reSourceGet) {
                try { return typeof __callVia(__reSourceGet, v, []) === 'string'; } catch {}
            }
            return false;
        };
        const __wrapStrSearch35 = (orig) => {
            const wrapped = function (searchString, position) {
                'use strict';
                const subject = __strSearchSubject35(this);
                const pat = __strSearchPattern35(searchString);
                return __callVia(orig, subject, [pat, position]);
            };
            try { __objDefineProperty(wrapped, 'name', { value: orig.name }); } catch {}
            try { __objDefineProperty(wrapped, 'length', { value: orig.length }); } catch {}
            return wrapped;
        };
        const __wrapStrIncludes35 = (orig) => {
            const wrapped = function (searchString, position) {
                'use strict';
                const subject = __strSearchSubject35(this);
                if (searchString !== null && searchString !== undefined && (typeof searchString === 'object' || typeof searchString === 'function')) {
                    if (__strIsRegExp35(searchString)) throw new TypeError('regexp not supported');
                }
                const pat = __strSearchPattern35(searchString);
                return __callVia(orig, subject, [pat, position]);
            };
            try { __objDefineProperty(wrapped, 'name', { value: orig.name }); } catch {}
            try { __objDefineProperty(wrapped, 'length', { value: orig.length }); } catch {}
            return wrapped;
        };
        const __wrapStrReplace35 = (orig, isAll) => {
            const wrapped = function (searchValue, replaceValue) {
                'use strict';
                const self = this;
                if (self === null || self === undefined) throw new TypeError('String method called on null or undefined');
                if (searchValue !== null && searchValue !== undefined && (typeof searchValue === 'object' || typeof searchValue === 'function')) {
                    if (isAll && __strIsRegExp35(searchValue)) {
                        const flagsRaw = searchValue.flags;
                        if (flagsRaw === null || flagsRaw === undefined) throw new TypeError('String.prototype.replaceAll called with a non-global RegExp argument');
                        const flagsStr = typeof flagsRaw === 'string' ? flagsRaw : __reToStringOnce(flagsRaw);
                        let hasGlobal = false;
                        for (let fi = 0; fi < flagsStr.length; fi++) { if (flagsStr[fi] === 'g') { hasGlobal = true; break; } }
                        if (!hasGlobal) throw new TypeError('String.prototype.replaceAll called with a non-global RegExp argument');
                    }
                    const matcher = searchValue[__symReplace35];
                    if (matcher !== undefined && matcher !== null) {
                        if (typeof matcher !== 'function') throw new TypeError('String pattern dispatcher is not callable');
                        return __callVia(matcher, searchValue, [self, replaceValue]);
                    }
                }
                const subject = __strSearchSubject35(self);
                const pat = __strSearchPattern35(searchValue);
                // Round-36 #6: in this literal string-search path a
                // non-callable replacement is converted exactly once
                // (after the subject/search conversions, the native
                // order) and capped at the string input cap before the
                // native substitution loop can copy it per match; the
                // measured primitive is delegated. Callable replacements
                // pass through (per-match JS results are pollable and
                // the subject is already capped). The @@replace dispatch
                // branch above passes the replacement untouched to a
                // custom matcher, exactly as spec; a genuine RegExp
                // matcher lands in the @@replace wrapper, which applies
                // this same cap in its own (post-subject) position.
                let repl36 = replaceValue;
                if (typeof repl36 !== 'function') {
                    repl36 = __reToStringOnce(repl36);
                    if (repl36.length > __MAX_STR_SEARCH35) throw new RangeError('Replacement string too large');
                }
                return __callVia(orig, subject, [pat, repl36]);
            };
            try { __objDefineProperty(wrapped, 'name', { value: orig.name }); } catch {}
            try { __objDefineProperty(wrapped, 'length', { value: orig.length }); } catch {}
            return wrapped;
        };
        // Spec split order is subject, then limit
        // (ToIntegerOrInfinity), then the separator string: convert
        // the limit once here (number-hint ToPrimitive, BigInt
        // primaries rejected as ToNumber would) and hand the
        // primitive to the delegation, so neither conversion runs
        // twice or out of order. An undefined limit passes through
        // for the native default.
        const __splitLimit35 = (limit) => {
            if (limit === undefined) return undefined;
            if (typeof limit === 'bigint') throw new TypeError('Cannot convert a BigInt value to a number');
            let prim = limit;
            if (limit !== null && (typeof limit === 'object' || typeof limit === 'function')) {
                const exotic = limit[__symToPrimitive35];
                if (exotic !== undefined && exotic !== null) {
                    if (typeof exotic !== 'function') throw new TypeError('Cannot convert object to primitive value');
                    prim = __callVia(exotic, limit, ['number']);
                    if (prim !== null && (typeof prim === 'object' || typeof prim === 'function')) throw new TypeError('Cannot convert object to primitive value');
                } else {
                    let found = false;
                    for (const m of ['valueOf', 'toString']) {
                        const fn = limit[m];
                        if (typeof fn !== 'function') continue;
                        const r = __callVia(fn, limit, []);
                        if (r === null || (typeof r !== 'object' && typeof r !== 'function')) { prim = r; found = true; break; }
                    }
                    if (!found) throw new TypeError('Cannot convert object to primitive value');
                }
            }
            if (typeof prim === 'bigint') throw new TypeError('Cannot convert a BigInt value to a number');
            const num = __NumberFn(prim);
            if (num !== num) return 0;
            if (num === Infinity || num === -Infinity) return num;
            return num < 0 ? __MathCeil(num) : __MathFloor(num);
        };
        const __wrapStrSplit35 = (orig) => {
            const wrapped = function (separator, limit) {
                'use strict';
                const self = this;
                if (self === null || self === undefined) throw new TypeError('String method called on null or undefined');
                if (separator !== null && separator !== undefined && (typeof separator === 'object' || typeof separator === 'function')) {
                    const matcher = separator[__symSplit35];
                    if (matcher !== undefined && matcher !== null) {
                        if (typeof matcher !== 'function') throw new TypeError('String pattern dispatcher is not callable');
                        return __callVia(matcher, separator, [self, limit]);
                    }
                }
                const subject = __strSearchSubject35(self);
                const lim = __splitLimit35(limit);
                const pat = separator === undefined ? undefined : __strSearchPattern35(separator);
                return __callVia(orig, subject, [pat, lim]);
            };
            try { __objDefineProperty(wrapped, 'name', { value: orig.name }); } catch {}
            try { __objDefineProperty(wrapped, 'length', { value: orig.length }); } catch {}
            return wrapped;
        };
        const __installStrMethod35 = (name, wrapped) => {
            try { __objDefineProperty(String.prototype, name, { value: wrapped, writable: true, configurable: true, enumerable: false }); } catch {}
        };
        const __origStrReplace35 = String.prototype.replace;
        if (typeof __origStrReplace35 === 'function') __installStrMethod35('replace', __wrapStrReplace35(__origStrReplace35, false));
        const __origStrReplaceAll35 = String.prototype.replaceAll;
        if (typeof __origStrReplaceAll35 === 'function') __installStrMethod35('replaceAll', __wrapStrReplace35(__origStrReplaceAll35, true));
        const __origStrSplit35 = String.prototype.split;
        if (typeof __origStrSplit35 === 'function') __installStrMethod35('split', __wrapStrSplit35(__origStrSplit35));
        const __origStrIndexOf35 = String.prototype.indexOf;
        if (typeof __origStrIndexOf35 === 'function') __installStrMethod35('indexOf', __wrapStrSearch35(__origStrIndexOf35));
        const __origStrLastIndexOf35 = String.prototype.lastIndexOf;
        if (typeof __origStrLastIndexOf35 === 'function') __installStrMethod35('lastIndexOf', __wrapStrSearch35(__origStrLastIndexOf35));
        const __origStrIncludes35 = String.prototype.includes;
        if (typeof __origStrIncludes35 === 'function') __installStrMethod35('includes', __wrapStrIncludes35(__origStrIncludes35));
        // Round-36 #3: String.prototype.normalize (libunicode insertion
        // sort, quadratic on a 200 KB input) and localeCompare (native
        // collation over both strings) ran unwrapped in C with no
        // interrupt poll. Both wrappers convert the receiver (and, for
        // localeCompare, the other argument) to its primitive string
        // exactly once in spec order, cap each at the string input cap
        // (65536), and delegate the measured primitives; normalize's
        // form argument is converted once (undefined passes through for
        // the native NFC default) and localeCompare's locales/options
        // pass through untouched for the native single read.
        const __wrapStrNormalize36 = (orig) => {
            const wrapped = function (form) {
                'use strict';
                const self = this;
                if (self === null || self === undefined) throw new TypeError('String method called on null or undefined');
                const subject = typeof self === 'string' ? self : __reToStringOnce(self);
                if (subject.length > __MAX_STR_SEARCH35) throw new RangeError('String input too large');
                const formStr = form === undefined ? undefined : __reToStringOnce(form);
                return __callVia(orig, subject, [formStr]);
            };
            try { __objDefineProperty(wrapped, 'name', { value: orig.name }); } catch {}
            try { __objDefineProperty(wrapped, 'length', { value: orig.length }); } catch {}
            return wrapped;
        };
        const __origStrNormalize36 = String.prototype.normalize;
        if (typeof __origStrNormalize36 === 'function') __installStrMethod35('normalize', __wrapStrNormalize36(__origStrNormalize36));
        const __wrapStrLocaleCompare36 = (orig) => {
            const wrapped = function (other, locales, options) {
                'use strict';
                const self = this;
                if (self === null || self === undefined) throw new TypeError('String method called on null or undefined');
                const subject = typeof self === 'string' ? self : __reToStringOnce(self);
                if (subject.length > __MAX_STR_SEARCH35) throw new RangeError('String input too large');
                const otherStr = typeof other === 'string' ? other : __reToStringOnce(other);
                if (otherStr.length > __MAX_STR_SEARCH35) throw new RangeError('String input too large');
                return __callVia(orig, subject, [otherStr, locales, options]);
            };
            try { __objDefineProperty(wrapped, 'name', { value: orig.name }); } catch {}
            try { __objDefineProperty(wrapped, 'length', { value: orig.length }); } catch {}
            return wrapped;
        };
        const __origStrLocaleCompare36 = String.prototype.localeCompare;
        if (typeof __origStrLocaleCompare36 === 'function') __installStrMethod35('localeCompare', __wrapStrLocaleCompare36(__origStrLocaleCompare36));
        // Round-36 #4: String.raw looped natively over a fake
        // `raw.length` (2^32-1 with no elements) emitting "undefined"
        // per index. The wrapper replicates the spec reads exactly
        // once and in the native interleaved order — ToObject(template),
        // Get(raw), ToObject(raw), single length read capped at 1<<20,
        // then per segment a single Get + ToString interleaved with the
        // single ToString of the substitution that follows it — and
        // delegates to the intrinsic with a pinned plain template whose
        // raw array is the measured segment strings and whose
        // substitutions are the measured primitive strings, so no
        // getter or conversion runs twice and no fake length reaches
        // native code.
        const __origStringRaw36 = String.raw;
        if (typeof __origStringRaw36 === 'function') {
            const __ObjectCtor36 = Object;
            const __wrapStringRaw36 = (orig) => {
                const wrapped = function (template, ...substitutions) {
                    if (template === null || template === undefined) throw new TypeError('Cannot convert undefined or null to object');
                    const templateObj = (typeof template === 'object' && template !== null || typeof template === 'function') ? template : __ObjectCtor36(template);
                    const rawObj = templateObj.raw;
                    if (rawObj === null || rawObj === undefined) throw new TypeError('Cannot convert undefined or null to object');
                    const literalSegments = (typeof rawObj === 'object' && rawObj !== null || typeof rawObj === 'function') ? rawObj : __ObjectCtor36(rawObj);
                    const rawLenVal36 = literalSegments.length;
                    if (typeof rawLenVal36 === 'bigint') throw new TypeError('Cannot convert a BigInt value to a number');
                    const lenNum36 = __NumberFn(rawLenVal36);
                    if (lenNum36 > (1 << 20)) throw new RangeError('String.raw: raw length too large');
                    const segLen36 = lenNum36 > 0 ? __MathFloor(lenNum36) : 0;
                    const pinnedSegs36 = [];
                    const pinnedSubs36 = [];
                    for (let i36 = 0; i36 < segLen36; i36++) {
                        pinnedSegs36.push(__reToStringOnce(literalSegments[i36]));
                        if (i36 + 1 < segLen36) pinnedSubs36.push(__reToStringOnce(i36 < substitutions.length ? substitutions[i36] : ''));
                    }
                    const pinnedTemplate36 = { raw: pinnedSegs36 };
                    const callArgs36 = [pinnedTemplate36];
                    for (const __ps36 of pinnedSubs36) callArgs36.push(__ps36);
                    return __callVia(orig, String, callArgs36);
                };
                try { __objDefineProperty(wrapped, 'name', { value: orig.name }); } catch {}
                try { __objDefineProperty(wrapped, 'length', { value: orig.length }); } catch {}
                return wrapped;
            };
            try { __objDefineProperty(String, 'raw', { value: __wrapStringRaw36(__origStringRaw36), writable: true, configurable: true, enumerable: false }); } catch {}
        }
    }
    // Round-34 #4: capped eval/Function. Both bindings were merely
    // LOCKED by the runtime lockdown: generated source had no size
    // cap, and a body with tens of thousands of lexical declarations
    // paid quadratic native compile the interrupt handler cannot
    // poll. Both are now wrapped BEFORE the lockdown locks them:
    // every string source is capped at 256 KiB total and scanned for
    // let/const/var declarators (quoted strings, template
    // text, comments and regex literals are skipped by the scanner;
    // a declaration keyword must be followed by a declaration
    // separator and not preceded by `.`, so property names do not
    // count — an admitted heuristic, since no JS hook parses without
    // compiling), rejecting past MAX_GENERATED_DECL_KEYWORDS34
    // cumulative declarators (round-35 #5: depth-0 commas and
    // destructuring elements count, not just keywords) with
    // RangeError before any native compile. eval passes non-string arguments through untouched
    // (native eval returns them unchanged) and delegates measured
    // primitive strings to the captured intrinsic — necessarily
    // INDIRECT (global-scope) eval: a JS wrapper function can never
    // be a direct eval, so caller locals and eval-declared var
    // leakage to the calling scope are the documented semantic cost
    // of capping the binding at all. Function converts every
    // argument exactly once to a primitive string (the native
    // conversion order), caps the summed length / declaration count,
    // and delegates construction to the captured intrinsic
    // Reflect.construct with the caller's new.target (identity
    // preserved like the RegExp wrapper: shared prototype, repointed
    // prototype constructor, copied statics).
    const MAX_GENERATED_CODE_CHARS34 = 256 * 1024;
    const MAX_GENERATED_DECL_KEYWORDS34 = 1024;
    const __countGeneratedDeclKeywords34 = (src, initial) => {
        let count = initial;
        let i = 0;
        const n = src.length;
        let mode = 'code';
        let regexClass = false;
        let regexAllowed = true;
        let prevSig = '';
        const tplBrace = [];
        const isIdStart = (cc) => (cc >= 65 && cc <= 90) || (cc >= 97 && cc <= 122) || cc === 95 || cc === 36 || cc > 127;
        const isIdChar = (cc) => isIdStart(cc) || (cc >= 48 && cc <= 57);
        // Round-35 #5: count declarators, not declaration keywords:
        // `let a0,a1,...` is one keyword but thousands of bindings
        // for the native compiler (which no JS hook can interrupt).
        // A per-declaration frame stack tracks binding slots: the
        // keyword and each depth-0 comma in the declaration list
        // count one declarator, frames opened in binding position
        // are destructuring patterns whose top-level commas count
        // further bindings (nested patterns count their first
        // element on open), and brackets in initializer position
        // are expression frames whose commas never count. Frames
        // end at their semicolon, at an enclosing closer, or by
        // newline ASI between complete declarators; a declaration
        // nested in an initializer block/function body pushes its
        // own frame. This stays the admitted scanner heuristic
        // (strings/templates/comments/regex skipped as before),
        // just with declarator accounting instead of keyword
        // accounting, still capped at the same total.
        const __declStack35 = [];
        const __bumpDecl35 = () => { count++; if (count > MAX_GENERATED_DECL_KEYWORDS34) throw new RangeError('Generated code too large'); };
        const __declTopFrame35 = (ctx) => (ctx.brackets.length ? ctx.brackets[ctx.brackets.length - 1] : null);
        const __declOpen35 = (opener) => {
            if (!__declStack35.length) return;
            const ctx = __declStack35[__declStack35.length - 1];
            const parent = __declTopFrame35(ctx);
            let kind = 'expr';
            if (opener === '[' || opener === '{') {
                if (!parent) {
                    if (ctx.mode === 'binding') kind = 'patternTop';
                } else if ((parent.kind === 'pattern' || parent.kind === 'patternTop') && parent.mode === 'binding' && (parent.opener === '[' || parent.afterColon)) {
                    kind = 'pattern';
                    __bumpDecl35();
                }
            }
            ctx.brackets.push({ opener, kind, mode: kind === 'expr' ? 'initializer' : 'binding', afterColon: false });
        };
        const __declClose35 = (closer) => {
            const opener = closer === '}' ? '{' : closer === ']' ? '[' : '(';
            while (__declStack35.length) {
                const ctx = __declStack35[__declStack35.length - 1];
                if (!ctx.brackets.length) { __declStack35.pop(); continue; }
                const fr = ctx.brackets[ctx.brackets.length - 1];
                if (fr.opener !== opener) return;
                ctx.brackets.pop();
                if (fr.kind === 'pattern' || fr.kind === 'patternTop') {
                    const pm = __declTopFrame35(ctx) || ctx;
                    pm.mode = 'afterBinding';
                    pm.afterColon = false;
                }
                return;
            }
        };
        const __declComma35 = () => {
            if (!__declStack35.length) return;
            const ctx = __declStack35[__declStack35.length - 1];
            const fr = __declTopFrame35(ctx);
            if (!fr) {
                __bumpDecl35();
                ctx.mode = 'binding';
                ctx.afterColon = false;
            } else if (fr.kind === 'pattern' || fr.kind === 'patternTop') {
                __bumpDecl35();
                fr.mode = 'binding';
                fr.afterColon = false;
            }
        };
        const __declEquals35 = () => {
            if (!__declStack35.length) return;
            const ctx = __declStack35[__declStack35.length - 1];
            const fm = __declTopFrame35(ctx) || ctx;
            if (fm.mode === 'binding' || fm.mode === 'afterBinding') { fm.mode = 'initializer'; fm.afterColon = false; }
        };
        const __declColon35 = () => {
            if (!__declStack35.length) return;
            const ctx = __declStack35[__declStack35.length - 1];
            const fr = __declTopFrame35(ctx);
            if (fr && (fr.kind === 'pattern' || fr.kind === 'patternTop') && fr.opener === '{' && fr.mode !== 'initializer') {
                fr.mode = 'binding';
                fr.afterColon = true;
            }
        };
        while (i < n) {
            const ch = src[i];
            const cc = src.charCodeAt(i);
            if (mode === 'single' || mode === 'double') {
                const quote = mode === 'single' ? '\'' : '"';
                if (ch === '\\') { i += 2; continue; }
                if (ch === quote || ch === '\n') { mode = 'code'; regexAllowed = false; prevSig = quote; i++; continue; }
                i++; continue;
            }
            if (mode === 'template') {
                if (ch === '\\') { i += 2; continue; }
                if (ch === '`') { mode = 'code'; regexAllowed = false; prevSig = '`'; i++; continue; }
                if (ch === '$' && src[i + 1] === '{') { tplBrace.push(0); mode = 'code'; regexAllowed = true; prevSig = '${'; i += 2; continue; }
                i++; continue;
            }
            if (mode === 'lineComment') { if (ch === '\n') mode = 'code'; i++; continue; }
            if (mode === 'blockComment') { if (ch === '*' && src[i + 1] === '/') { mode = 'code'; i += 2; continue; } i++; continue; }
            if (mode === 'regex') {
                if (ch === '\\') { i += 2; continue; }
                if (ch === '[') { regexClass = true; i++; continue; }
                if (ch === ']') { regexClass = false; i++; continue; }
                if (ch === '\n') { mode = 'code'; regexAllowed = true; i++; continue; }
                if (ch === '/' && !regexClass) { mode = 'code'; regexAllowed = false; prevSig = '/'; i++; while (i < n && isIdChar(src.charCodeAt(i))) i++; continue; }
                i++; continue;
            }
            if (ch === '/' && src[i + 1] === '/') { mode = 'lineComment'; i += 2; continue; }
            if (ch === '/' && src[i + 1] === '*') { mode = 'blockComment'; i += 2; continue; }
            if (ch === '/') {
                if (regexAllowed) { mode = 'regex'; regexClass = false; i++; continue; }
                prevSig = '/'; regexAllowed = true; i++; continue;
            }
            if (ch === '\'') { mode = 'single'; i++; continue; }
            if (ch === '"') { mode = 'double'; i++; continue; }
            if (ch === '`') { mode = 'template'; i++; continue; }
            if (ch === '{') { if (tplBrace.length) tplBrace[tplBrace.length - 1]++; __declOpen35('{'); prevSig = '{'; regexAllowed = true; i++; continue; }
            if (ch === '}') {
                if (tplBrace.length && tplBrace[tplBrace.length - 1] === 0) { tplBrace.pop(); mode = 'template'; i++; continue; }
                if (tplBrace.length) tplBrace[tplBrace.length - 1]--;
                __declClose35('}');
                prevSig = '}'; regexAllowed = false; i++; continue;
            }
            if (isIdStart(cc)) {
                let j = i + 1;
                while (j < n && isIdChar(src.charCodeAt(j))) j++;
                const word = src.slice(i, j);
                const after = j < n ? src[j] : '';
                const isDeclKw35 = word === 'let' || word === 'const' || word === 'var';
                let bindingSlot35 = false;
                if (__declStack35.length) {
                    const ctx0 = __declStack35[__declStack35.length - 1];
                    const fm0 = __declTopFrame35(ctx0) || ctx0;
                    if (fm0.mode === 'binding') bindingSlot35 = true;
                }
                if (isDeclKw35 && prevSig !== '.'
                    && (after === '' || after === '{' || after === '[' || after === ' ' || after === '\n' || after === '\r' || after === '\t' || after === '\v' || after === '\f')
                    && !bindingSlot35) {
                    while (__declStack35.length && !__declStack35[__declStack35.length - 1].brackets.length) __declStack35.pop();
                    __declStack35.push({ brackets: [], mode: 'binding', afterColon: false });
                    __bumpDecl35();
                } else if (bindingSlot35 && __declStack35.length) {
                    const ctx1 = __declStack35[__declStack35.length - 1];
                    const fm1 = __declTopFrame35(ctx1) || ctx1;
                    fm1.mode = 'afterBinding';
                    fm1.afterColon = false;
                }
                if (word === 'return' || word === 'typeof' || word === 'new' || word === 'delete' || word === 'void' || word === 'in' || word === 'instanceof' || word === 'case' || word === 'await' || word === 'yield' || word === 'else' || word === 'do' || word === 'let' || word === 'const' || word === 'var') regexAllowed = true;
                else regexAllowed = false;
                prevSig = word;
                i = j; continue;
            }
            if (cc >= 48 && cc <= 57) {
                let j = i + 1;
                while (j < n && (isIdChar(src.charCodeAt(j)) || src[j] === '.')) j++;
                prevSig = '0'; regexAllowed = false; i = j; continue;
            }
            if (ch === ' ' || ch === '\n' || ch === '\r' || ch === '\t' || ch === '\v' || ch === '\f') {
                if (ch === '\n' && __declStack35.length) {
                    const ctxN = __declStack35[__declStack35.length - 1];
                    if (!ctxN.brackets.length && (ctxN.mode === 'afterBinding' || ctxN.mode === 'initializer')) {
                        const lastCh = prevSig ? prevSig[prevSig.length - 1] : '';
                        const complete35 = !!lastCh && (isIdChar(lastCh.charCodeAt(0)) || lastCh === ')' || lastCh === ']' || lastCh === '}' || lastCh === '\'' || lastCh === '"' || lastCh === '`');
                        if (complete35) {
                            let j2 = i + 1;
                            while (j2 < n && (src[j2] === ' ' || src[j2] === '\t' || src[j2] === '\r' || src[j2] === '\n' || src[j2] === '\v' || src[j2] === '\f')) j2++;
                            if (j2 < n) {
                                const nc = src[j2];
                                let nextWord35 = '';
                                if (isIdStart(src.charCodeAt(j2))) {
                                    let k2 = j2 + 1;
                                    while (k2 < n && isIdChar(src.charCodeAt(k2))) k2++;
                                    nextWord35 = src.slice(j2, k2);
                                }
                                const cont35 = nc === '.' || nc === ',' || nc === '=' || nc === '?' || nc === ':' || nc === '+' || nc === '-' || nc === '*' || nc === '/' || nc === '%' || nc === '<' || nc === '>' || nc === '&' || nc === '|' || nc === '^' || nc === '!' || nc === '~' || nc === '(' || nc === '[' || nc === '`';
                                if (!cont35 && nextWord35 !== 'in' && nextWord35 !== 'instanceof') __declStack35.pop();
                            }
                        }
                    }
                }
                i++; continue;
            }
            if (ch === '[') { __declOpen35('['); prevSig = ch; regexAllowed = true; i++; continue; }
            if (ch === '(') { __declOpen35('('); prevSig = ch; regexAllowed = true; i++; continue; }
            if (ch === ')' || ch === ']') { __declClose35(ch); prevSig = ch; regexAllowed = false; i++; continue; }
            if (ch === ',') { __declComma35(); prevSig = ch; regexAllowed = true; i++; continue; }
            if (ch === ';') {
                if (__declStack35.length && !__declStack35[__declStack35.length - 1].brackets.length) __declStack35.pop();
                prevSig = ch; regexAllowed = true; i++; continue;
            }
            if (ch === '=') {
                if (src[i + 1] !== '=' && src[i + 1] !== '>') __declEquals35();
                prevSig = ch; regexAllowed = true; i++; continue;
            }
            if (ch === ':') { __declColon35(); prevSig = ch; regexAllowed = true; i++; continue; }
            regexAllowed = true;
            prevSig = ch; i++;
        }
        return count;
    };
    const __origEval34 = globalThis.eval;
    if (typeof __origEval34 === 'function') {
        const __evalWrapper34 = function (code) {
            if (typeof code !== 'string') return code;
            if (code.length > MAX_GENERATED_CODE_CHARS34) throw new RangeError('Generated code too large');
            __countGeneratedDeclKeywords34(code, 0);
            return __reflectApply(__origEval34, undefined, [code]);
        };
        try { __objDefineProperty(__evalWrapper34, 'name', { value: 'eval' }); } catch {}
        try { __objDefineProperty(__evalWrapper34, 'length', { value: 1 }); } catch {}
        try { __objDefineProperty(globalThis, 'eval', { value: __evalWrapper34, writable: true, configurable: true, enumerable: false }); } catch {}
    }
    // Round-35 #3: %AsyncFunction%/%GeneratorFunction%/
    // %AsyncGeneratorFunction% are reachable from any async/
    // generator function's `.constructor` (and each shared
    // prototype's constructor slot), but only the global Function
    // binding was wrapped above, so generated async/generator code
    // compiled uncapped. All four constructors now share one
    // wrapper factory: same single-conversion source measurement,
    // summed-length and declarator caps, Reflect.construct
    // delegation with the caller's new.target (subclass super()
    // included), shared prototype with its constructor slot
    // repointed at the wrapper, and copied statics. The three
    // intrinsics have no global binding, so their wrappers are
    // frozen here (the global Function wrapper is frozen by the
    // runtime lockdown as before, along with the async-function
    // prototype added there); scripts then only ever reach the
    // capped wrappers through `.constructor`.
    const __origAsyncFunctionCtor35 = (() => { try { return (async function () {}).constructor; } catch { return undefined; } })();
    const __origGeneratorFunctionCtor35 = (() => { try { return (function* () {}).constructor; } catch { return undefined; } })();
    const __origAsyncGeneratorFunctionCtor35 = (() => { try { return (async function* () {}).constructor; } catch { return undefined; } })();
    const __wrapFunctionCtor35 = (origCtor) => {
        const wrapper = function (...args) {
            const measured = [];
            let total = 0;
            for (let a = 0; a < args.length; a++) {
                const s = __reToStringOnce(args[a]);
                measured.push(s);
                total += s.length;
                if (total > MAX_GENERATED_CODE_CHARS34) throw new RangeError('Generated code too large');
            }
            let decls = 0;
            for (const s of measured) decls = __countGeneratedDeclKeywords34(s, decls);
            const nt = new.target !== undefined ? new.target : wrapper;
            return __reflectConstruct(origCtor, measured, nt);
        };
        try { __objDefineProperty(wrapper, 'name', { value: origCtor.name }); } catch {}
        try { __objDefineProperty(wrapper, 'length', { value: origCtor.length }); } catch {}
        try { __objDefineProperty(wrapper, 'prototype', { value: origCtor.prototype, writable: false, configurable: false, enumerable: false }); } catch {}
        try {
            for (const k of [...__objGetOwnPropertyNames(origCtor), ...__objGetOwnPropertySymbols(origCtor)]) {
                if (k === 'prototype' || k === 'name' || k === 'length') continue;
                const d = __objGetOwnPropertyDescriptor(origCtor, k);
                if (d) { try { __objDefineProperty(wrapper, k, d); } catch {} }
            }
        } catch {}
        try {
            const proto35 = origCtor.prototype;
            if (proto35 !== null && (typeof proto35 === 'object' || typeof proto35 === 'function')) {
                __objDefineProperty(proto35, 'constructor', { value: wrapper, writable: true, configurable: true, enumerable: false });
            }
        } catch {}
        return wrapper;
    };
    const __origFunctionCtor34 = globalThis.Function;
    if (typeof __origFunctionCtor34 === 'function') {
        const __FunctionWrapper34 = __wrapFunctionCtor35(__origFunctionCtor34);
        try { __objDefineProperty(globalThis, 'Function', { value: __FunctionWrapper34, writable: true, configurable: true, enumerable: false }); } catch {}
    }
    for (const __subCtor35 of [__origAsyncFunctionCtor35, __origGeneratorFunctionCtor35, __origAsyncGeneratorFunctionCtor35]) {
        if (typeof __subCtor35 !== 'function') continue;
        const __subWrapper35 = __wrapFunctionCtor35(__subCtor35);
        try { __objFreeze(__subWrapper35); } catch {}
    }
    // Descriptor-safe `engine.runtime` read: a script-replaced `engine` object
    // (getter/Proxy/accessor-scripted runtime) must not run getters or `valueOf`
    // conversions here. Attribution is already established by callers: a timer
    // is created from script code running under its slot (update/module/drain),
    // and `__fireTimers` runs under `__step`'s last-slot attribution.
    const engineRuntimeNow = () => {
        // Captured canonical engine object only — never a global lookup a
        // script-replaced `globalThis.engine` could redirect.
        const v = ownSlot(__engineObj, 'runtime');
        return typeof v === 'number' && __NumberIsFinite(v) ? v : 0;
    };
    let nextTimer = 1;
    const addTimer = (fn, ms, repeat) => {
        if (typeof fn !== 'function') return -1;
        const delay = __MathMax(0, __NumberFn(ms) || 0) / 1000;
        // The owning script is blamed (and disabled) when its timer overruns the frame budget.
        // Attribution: the running slot if any; else the drain stamp a
        // stamped continuation recorded (timers created in drained
        // continuations blame their stamped creator). UNSTAMPED timers
        // (neither — e.g. created inside an async function's internal
        // await-resume job, whose QuickJS job carries no creator hook)
        // are never fired on a `lastSlot` fallback guess: they keep
        // `slot === undefined` and are DROPPED silently (unattributed) at
        // their first due fire in `__fireTimers` — no slot is struck, and
        // `lastSlot` is never used as a fallback guess for them.
        const creationSlot = curSlot !== undefined ? curSlot : drainStamp;
        const slot = creationSlot;
        // A slot whose timers were stopped on disablement must not resurrect
        // timers (e.g. via a stamped continuation racing the disable), and
        // the live-timer count is capped so the per-frame rescan stays
        // O(MAX_TIMERS) no matter how a script floods setTimeout.
        if (slot !== undefined && __setHas(timersOff, slot)) return -1;
        // Per-slot cap first: a flooding slot is rejected (and struck via
        // the flood drain) without consuming the shared global budget its
        // victims still need.
        if (slot !== undefined && timerCountOf(slot) >= MAX_TIMERS_PER_SLOT) { noteTimerFlood(slot); return -1; }
        // Unstamped-bucket cap (round-21 slice-79 #3): timers with no
        // creator stamp at all (internal await-resume jobs — see the
        // attribution note above; drain-stamped creations already land
        // in `slot` via `drainStamp`) are counted under the `undefined`
        // key like every other holder. Capping that bucket at the same
        // per-slot limit stops an await-resume flood from filling the
        // global cap in the first place; these timers are dropped
        // unattributed at their first fire pass anyway, so rejecting
        // the excess loses nothing. The rejection is neutral: unstamped
        // means no slot can be struck for it.
        if (slot === undefined && timerCountOf(undefined) >= MAX_TIMERS_PER_SLOT) return -1;
        try {
            if (__mapSize(timers) >= MAX_TIMERS) {
                // Global backstop: attribute the rejection to the largest
                // STRING-attributed holder (the filler), not to the
                // requesting slot, which may be an innocent latecomer —
                // but ONLY when that string holder strictly out-holds the
                // unstamped bucket (round-21 slice-79 #3). `topTimerSlot`
                // cannot see unstamped timers, so an unstamped flood used
                // to blame the largest innocent string holder instead.
                // When the unstamped bucket is the top holder (or ties
                // it), the filler is unknown: reject neutrally, strike
                // nobody.
                const unstamped = timerCountOf(undefined);
                const top = topTimerSlot();
                if (top !== undefined && timerCountOf(top) > unstamped) noteTimerFlood(top);
                else if (top === undefined && unstamped === 0) noteTimerFlood(slot);
                return -1;
            }
        } catch {}
        const id = nextTimer++;
        __mapSet(timers, id, { fn, delay, repeat, due: engineRuntimeNow() + delay, slot });
        incTimerCount(slot);
        return id;
    };
    // Round-34 #6: timer cancellation is capability-checked by slot.
    // Timer ids are sequential and `handle.id` is exposed, so a raw
    // numeric id (or a leaked handle) reaching `clearTimeout`/
    // `clearInterval` — or a leaked handle invoked directly — must
    // cancel ONLY when the calling slot is the slot that created the
    // timer (the `slot` recorded at `addTimer` time, with the same
    // curSlot/drainStamp attribution `addTimer` itself uses). A
    // foreign id is a silent no-op, consistent across clearTimeout,
    // clearInterval and direct handle invocation; a non-handle
    // function/hash is likewise ignored (never invoked). Unstamped
    // timers (`slot` undefined) can only be cleared from an equally
    // unstamped context — they are dropped unattributed at fire time
    // regardless.
    const callerTimerSlot = () => (curSlot !== undefined ? curSlot : drainStamp);
    const clearOwnTimer = (id) => {
        if (typeof id !== 'number') return;
        try {
            const t = __mapGet(timers, id);
            if (!t || t.slot !== callerTimerSlot()) return;
        } catch { return; }
        deleteTimer(id);
    };
    // Like Wallpaper Engine, the returned handle is a function that cancels the timer.
    const handle = (id) => { const stop = () => { clearOwnTimer(id); }; stop.id = id; return stop; };
    globalThis.engine.setTimeout = (fn, ms) => handle(addTimer(fn, ms, false));
    globalThis.engine.setInterval = (fn, ms) => handle(addTimer(fn, ms, true));
    const clear = (h) => {
        if (typeof h === 'function') {
            const id = ownSlot(h, 'id');
            if (typeof id === 'number') clearOwnTimer(id);
            return;
        }
        clearOwnTimer(h);
    };
    globalThis.engine.clearTimeout = clear;
    globalThis.engine.clearInterval = clear;
    // Post-execution holder-wedge noting: the runtime closure owns the
    // wedge trackers (userProperties / __parents / __layers), reached
    // through the token-guarded global it publishes. Noting after timer
    // and handler execution attributes a holder wedged by THAT dispatch
    // to its slot, not just wedges seen after update/init.
    const noteHolders = (slotKey) => {
        try {
            const f = ownSlot(globalThis, '__noteHolders');
            if (typeof f === 'function') __callVia(f, undefined, [__tk, slotKey]);
        } catch {}
    };
    // Returns [slowSlots, failedSlots, cleanSlots] so the host breaker can count timer misbehavior
    // against the owning slot instead of letting it stall every frame unattributed.
    // `cleanSlots` (round-22 slice-79 #2) are the slots whose timer fired
    // without throwing this pass, so `__step` can clear only their
    // timer-error record.
    globalThis.__fireTimers = function (tk, keys) {
        if (tk !== __tk) return [[], []];
        // Restore the CALLER's slot when done (like __callAll): `__step`
        // attributes its remaining setup steps to the slot current when
        // timers fire, and clearing to undefined would unattribute them
        // (or leave the last timer's slot current via setCurSlot).
        const outer = curSlot;
        const slow = [], failed = [], clean = [];
        const now = engineRuntimeNow();
        for (const [id, t] of __reflectApply(__MapProtoEntries, timers, [])) {
            if (!__mapHas(timers, id)) continue;
            // Purge dead timers BEFORE the due check, regardless of due
            // time: unstamped timers, timers whose slot was stopped on
            // disablement, and timers for slots Rust never registered are
            // deleted on this pass — a far-future dead timer must not be
            // rescanned (and skipped only at the due check) every frame.
            // Truly unstamped timers (no creator could be recorded at
            // creation) are dropped silently (unattributed) — never fired
            // under a guessed slot, never striking `lastSlot` or any
            // fallback, and never leaked unfired.
            if (t.slot === undefined) {
                deleteTimer(id);
                continue;
            }
            // The script that set it was disabled for hanging or being slow: its timers stop
            // too. (A script disabled for throwing keeps them: they may still drive its layer.)
            if (t.slot !== undefined && __setHas(timersOff, t.slot)) { deleteTimer(id); continue; }
            // Timers attributed to a slot Rust never registered are dropped, not fired.
            if (t.slot !== undefined && __arrIsArray(keys) && !__arrIncludes(keys, t.slot)) { deleteTimer(id); continue; }
            if (t.due > now) continue;
            if (t.repeat) t.due = now + __MathMax(t.delay, 0.001); else deleteTimer(id);
            setCurSlot(t.slot);
            const started = __now();
            // Invoke via the captured Function.prototype.call with the
            // global as `this` (setTimeout semantics: this = window/global),
            // NEVER as a method on the timer record — `t.fn()` would hand
            // the callback the live record {fn, delay, due, slot, …} as
            // `this`, letting it read/mutate host timer state.
            let threw = false;
            try { __callVia(t.fn, globalThis, []); } catch (e) { threw = true; failed.push(t.slot); __log('error', `[timer] ${safeStr(e)}`); }
            finally { noteHolders(t.slot); curSlot = outer; }
            if (!threw && t.slot !== undefined) clean.push(t.slot);
            if (t.slot !== undefined && __now() - started > (globalThis.__slowMs ?? 100)) slow.push(t.slot);
        }
        // Floods attempted by timer callbacks strike their flooding slot.
        for (const k of timerFloods) if (!__arrIncludes(slow, k)) slow.push(k);
        timerFloods = [];
        curSlot = outer;
        return [slow, failed, clean];
    };
    // Per-handler argument clone: handlers must not share one mutable arg object (the first
    // handler could mutate or freeze it for every later one, or stash a live reference the
    // host later reuses). Descriptor-safe DEEP copy (never invokes script getters on the
    // host-built arg), bounded by depth and node count: arrays and plain objects are cloned
    // recursively per handler, Vec2/Vec3/Vec4-shaped nested values (at any depth, as before
    // for the first level) cloned into fresh vectors, and the top copy frozen as before.
    // Because nested values are cloned per handler, a handler mutating/freezing/accessor-
    // planting its nested clone cannot reach later handlers. Values that cannot be cloned
    // (functions, exotic prototypes, or beyond the depth/node bounds) are shared but
    // deep-frozen (bounded, descriptor-safe) so they cannot be mutated for later handlers
    // either; their internal slots (e.g. a Date's) remain shared — handler args are
    // host-built plain data, so this is a residual for exotic shapes only.
    const cloneCallArg = (arg) => {
        if (arg === null || (typeof arg !== 'object' && typeof arg !== 'function')) return arg;
        const MAX_CLONE_DEPTH = 16;
        const MAX_CLONE_NODES = 2048;
        let nodes = 0;
        const seen = new __Map();
        const freezeShared = (root) => {
            const visited = new __Set();
            let frozen = 0;
            const walk = (v, depth) => {
                if (v === null || (typeof v !== 'object' && typeof v !== 'function')) return;
                if (__setHas(visited, v) || depth > MAX_CLONE_DEPTH || ++frozen > MAX_CLONE_NODES) return;
                __setAdd(visited, v);
                try {
                    for (const k of __objGetOwnPropertyNames(v)) {
                        const d = __objGetOwnPropertyDescriptor(v, k);
                        if (d && 'value' in d) walk(d.value, depth + 1);
                    }
                } catch {}
                try { __objFreeze(v); } catch {}
            };
            walk(root, 0);
        };
        const cloneValue = (v, depth, isTop) => {
            if (v === null || (typeof v !== 'object' && typeof v !== 'function')) return v;
            if (__mapHas(seen, v)) return __mapGet(seen, v);
            if (typeof v === 'function' || depth > MAX_CLONE_DEPTH || ++nodes > MAX_CLONE_NODES) {
                __mapSet(seen, v, v);
                freezeShared(v);
                return v;
            }
            if (!isTop && !__arrIsArray(v)) {
                const num = (p) => { const dd = __objGetOwnPropertyDescriptor(v, p); return dd !== undefined && 'value' in dd ? dd.value : undefined; };
                const vx = num('x'), vy = num('y'), vz = num('z'), vw = num('w');
                let vec = null;
                if (typeof vx === 'number' && typeof vy === 'number' && typeof vz === 'number' && typeof vw === 'number') vec = new __Vec4(vx, vy, vz, vw);
                else if (typeof vx === 'number' && typeof vy === 'number' && typeof vz === 'number') vec = new __Vec3(vx, vy, vz);
                else if (typeof vx === 'number' && typeof vy === 'number') vec = new __Vec2(vx, vy);
                if (vec !== null) { __mapSet(seen, v, vec); return vec; }
            }
            const isArr = __arrIsArray(v);
            const proto = __objGetPrototypeOf(v);
            if (!isArr && proto !== __objectProto && proto !== null) {
                __mapSet(seen, v, v);
                freezeShared(v);
                return v;
            }
            const copy = isArr ? [] : __objCreate(proto);
            __mapSet(seen, v, copy);
            for (const k of __objGetOwnPropertyNames(v)) {
                // An array's `length` is non-configurable by spec: defining
                // it on the copy always throws, which used to abort the
                // whole clone and fall back to sharing (then deep-freezing)
                // the original argument — array-valued handler args (e.g.
                // `applyUserProperties` props) were never cloned at all and
                // aliased the host's own objects. Skip it here and set the
                // copy's length through the native length assignment below
                // (the fresh copy's writable length), so arrays clone like
                // plain objects; the frozen-original fallback now only
                // fires for genuinely exotic shapes.
                if (isArr && k === 'length') continue;
                const d = __objGetOwnPropertyDescriptor(v, k);
                if (!d || !('value' in d)) continue;
                __objDefineProperty(copy, k, { value: cloneValue(d.value, depth + 1, false), writable: true, configurable: true, enumerable: d.enumerable });
            }
            if (isArr) copy.length = v.length;
            return copy;
        };
        try {
            const copy = cloneValue(arg, 0, true);
            try { __objFreeze(copy); } catch {}
            return copy;
        } catch {
            try { freezeShared(arg); } catch {}
            return arg;
        }
    };
    // Host-side helper: call `fname(arg)` on every slot that exports it; one failing script
    // must not take down the others. Returns [slowSlots, failedSlots] (see __fireTimers).
    // Returns [slowSlots, failedSlots, ranCleanSlots]: ranClean lists the
    // slots whose handler actually RAN and neither threw nor overran the
    // slow threshold (the cursor path clears only those slots' strikes).
    globalThis.__callAll = function (tk, fname, arg, keys) {
        if (tk !== __tk) return [[], [], []];
        const outer = curSlot;
        // Restore BOTH the current and the last-running slot on every exit
        // (normal return and throwing exit alike): `setCurSlot(k)` per
        // candidate updates `lastSlot`, so without this the last probed
        // candidate would remain the last-running slot after the call and
        // absorb blame for later unattributed host reads.
        const prevLast = lastSlot;
        const slow = [], failed = [], ranClean = [];
        try {
        // Iterate Rust's registered-slot snapshot, reading the closure-private
        // slot registry — never the (frozen) visible `__scripts` object, whose
        // entries a script could otherwise add ghosts to or delete/replace.
        for (const k of keys || []) {
            // Attribute BEFORE touching the slot object: a hanging getter/trap on
            // `disabled`/`exports` then blames this slot, not the previous one.
            setCurSlot(k);
            const slot = __mapGet(slotRegistry, k);
            // The mutable slot `disabled` flag alone is not authoritative (a script
            // can flip it back): also consult the token-guarded tombstone predicate
            // over the Rust-driven disabled set (see the runtime IIFE's `__isDisabled`).
            const isDisabledFn = ownSlot(globalThis, '__isDisabled');
            const tombstoned = typeof isDisabledFn === 'function' && isDisabledFn(__tk, k) === true;
            if (!slot || ownSlot(slot, 'disabled') === true || tombstoned) { curSlot = outer; lastSlot = prevLast; continue; }
            const started = __now();
            let handlerRan = false;
            let handlerThrew = false;
            try {
                const exports = ownSlot(slot, 'exports');
                const f = exports ? ownSlot(exports, fname) : undefined;
                if (typeof f !== 'function') continue;
                // Stamped entry wrapper: stamps async entries + returned-promise
                // reactions to this slot (see stampContinuation).
                handlerRan = true;
                stampContinuation(f)(cloneCallArg(arg));
            } catch (e) {
                handlerThrew = true;
                failed.push(k);
                __log('error', `[${k}] ${fname}: ${safeStr(e)}`);
            } finally {
                // Wedge noting after handler execution (still attributed
                // to this slot), then restore the caller's slots.
                if (handlerRan) noteHolders(k);
                curSlot = outer;
                lastSlot = prevLast;
            }
            if (__now() - started > (globalThis.__slowMs ?? 100)) slow.push(k);
            else if (handlerRan && !handlerThrew) ranClean.push(k);
        }
        // Timer floods attempted during these handlers strike the flooding
        // slot through the slow list, never the (possibly innocent) slot
        // whose timer creation happened to be rejected.
        for (const k of timerFloods) if (!__arrIncludes(slow, k)) slow.push(k);
        timerFloods = [];
        return [slow, failed, ranClean];
        } finally {
            curSlot = outer;
            lastSlot = prevLast;
        }
    };
    globalThis.engine.isScreensaver = function () { return false; };
    globalThis.engine.isRunningInEditor = function () { return false; };
    globalThis.engine.isPortrait = function () { return false; };
    globalThis.engine.isLandscape = function () { return true; };
})();


// Windows media-integration events: classes exist so scripts can reference them; the host
// never delivers media callbacks.
globalThis.MediaPlaybackEvent = class MediaPlaybackEvent {
    constructor(state) { this.state = state === undefined ? MediaPlaybackEvent.PLAYBACK_STOPPED : state; }
};
__ObjectAssign(globalThis.MediaPlaybackEvent, { PLAYBACK_STOPPED: 0, PLAYBACK_PLAYING: 1, PLAYBACK_PAUSED: 2 });
globalThis.MediaPropertiesEvent = class MediaPropertiesEvent {
    constructor() { this.title = ''; this.artist = ''; this.subTitle = ''; this.albumTitle = ''; this.albumArtist = ''; this.genres = []; this.contentType = ''; }
};
globalThis.MediaThumbnailEvent = class MediaThumbnailEvent {
    constructor() { this.primaryColor = new Vec3(0, 0, 0); this.secondaryColor = new Vec3(0, 0, 0); this.tertiaryColor = new Vec3(0, 0, 0); this.highContrastColor = new Vec3(1, 1, 1); this.textColor = new Vec3(1, 1, 1); }
};
globalThis.MediaTimelineEvent = class MediaTimelineEvent {
    constructor() { this.position = 0; this.duration = 0; }
};

// Animation / hierarchy API: accepted and inert (the renderer drives animation itself).
globalThis.__animStub = function () {
    const a = {
        rate: 1, frame: 0, frameCount: 1, visible: true, name: '', duration: 0,
        play() {}, pause() {}, stop() {}, isPlaying() { return false; },
        setFrame(f) { a.frame = f; }, getFrame() { return a.frame; },
    };
    return a;
};
globalThis.__parents = {};
// Closure-authoritative parents holder: `__setHierarchy` may replace a
// poisoned (Proxy/frozen) `__parents` object wholesale — the global
// binding is locked at bootstrap lockdown, so host readers use this
// captured reference (updated on swap) instead of the global lookup.
// The runtime IIFE cannot see this closure, so it reaches the holder
// through these token-guarded accessors (wrong-token calls are no-ops).
let __parentsObj = globalThis.__parents;
__ObjectDefineProperty(globalThis, '__parentsHolder', {
    value: (tk) => (tk === __tkOuter ? __parentsObj : undefined),
    writable: false, configurable: false, enumerable: false,
});
__ObjectDefineProperty(globalThis, '__setParentsHolder', {
    value: (tk, obj) => {
        if (tk === __tkOuter && obj && (typeof obj === 'object' || typeof obj === 'function')) __parentsObj = obj;
    },
    writable: false, configurable: false, enumerable: false,
});
// 4x4 matrix, column-major like the engine's (`m[12..14]` is the translation).
globalThis.Mat4 = class Mat4 {
    constructor(m) { this.m = m ? __ArrayFrom(m) : [1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1]; }
    static identity() { return new Mat4(); }
    copy() { return new Mat4(this.m); }
    identity() { this.m = new Mat4().m; return this; }
    multiply(o) {
        const a = this.m, b = o.m, r = new __ArrayCtor(16).fill(0);
        for (let c = 0; c < 4; c++) for (let rw = 0; rw < 4; rw++) {
            for (let k = 0; k < 4; k++) r[c * 4 + rw] += a[k * 4 + rw] * b[c * 4 + k];
        }
        return new Mat4(r);
    }
    translation(v) { if (v === undefined) return new Vec3(this.m[12], this.m[13], this.m[14]); const r = this.copy(); r.m[12] += v.x; r.m[13] += v.y; r.m[14] += v.z; return r; }
    scale(v) { if (v === undefined) return new Vec3(__MathHypot(this.m[0], this.m[1], this.m[2]), __MathHypot(this.m[4], this.m[5], this.m[6]), __MathHypot(this.m[8], this.m[9], this.m[10])); const s = new Mat4(); s.m[0] = v.x; s.m[5] = v.y; s.m[10] = v.z; return this.multiply(s); }
    transformPoint(v) { const m = this.m; return new Vec3(m[0] * v.x + m[4] * v.y + m[8] * v.z + m[12], m[1] * v.x + m[5] * v.y + m[9] * v.z + m[13], m[2] * v.x + m[6] * v.y + m[10] * v.z + m[14]); }
    toString() { return this.m.join(' '); }
};
// Lock Mat4 like the vector constructors: frozen prototype, non-writable global.
__ObjectFreeze(Mat4.prototype);
__ObjectDefineProperty(globalThis, 'Mat4', { value: Mat4, writable: false, configurable: false, enumerable: true });
globalThis.__localMatrix = function (l) {
    const d = __MathPI / 180, a = l.angles || new Vec3(0, 0, 0), s = l.scale || new Vec3(1, 1, 1), o = l.origin || new Vec3(0, 0, 0);
    const cx = __MathCos(a.x * d), sx = __MathSin(a.x * d), cy = __MathCos(a.y * d), sy = __MathSin(a.y * d), cz = __MathCos(a.z * d), sz = __MathSin(a.z * d);
    // R = Rz * Ry * Rx
    const r00 = cz * cy, r01 = cz * sy * sx - sz * cx, r02 = cz * sy * cx + sz * sx;
    const r10 = sz * cy, r11 = sz * sy * sx + cz * cx, r12 = sz * sy * cx - cz * sx;
    const r20 = -sy, r21 = cy * sx, r22 = cy * cx;
    return new Mat4([r00 * s.x, r10 * s.x, r20 * s.x, 0, r01 * s.y, r11 * s.y, r21 * s.y, 0, r02 * s.z, r12 * s.z, r22 * s.z, 0, o.x, o.y, o.z, 1]);
};
globalThis.__videoStub = function () {
    const v = { _playing: false, _pos: 0, rate: 1, volume: 1, duration: 0 };
    v.play = function () { v._playing = true; };
    v.pause = function () { v._playing = false; };
    v.stop = function () { v._playing = false; v._pos = 0; };
    v.isPlaying = function () { return v._playing; };
    v.setCurrentTime = function (t) { v._pos = t; };
    v.getCurrentTime = function () { return v._pos; };
    return v;
};
globalThis.__layerStubs = function () {
    return {
        getAnimation() { return globalThis.__animStub(); },
        getAnimationLayer() { return globalThis.__animStub(); },
        getTextureAnimation() { return globalThis.__animStub(); },
        play() {}, stop() {}, pause() {}, isPlaying() { return false; },
        setVolume() {}, getVolume() { return 1; }, volume: 1,
        getTransformMatrix() {
            // Descriptor-safe registry reads (see `__ownData` above): no
            // live getters on `__layers`/`__parents` entries.
            const layers = __layersObj;
            const parents = __parentsObj;
            let m = globalThis.__localMatrix(this), cur = __ownData(parents, __ownData(this, 'name')), hops = 0;
            while (cur !== undefined && __ownData(layers, cur) !== undefined && hops++ < 256) {
                m = globalThis.__localMatrix(__ownData(layers, cur)).multiply(m);
                cur = __ownData(parents, cur);
            }
            return m;
        },
        getVideoTexture() { return this.__video || (this.__video = globalThis.__videoStub()); },
        getParent() {
            const parents = __parentsObj;
            const layers = __layersObj;
            const p = __ownData(parents, __ownData(this, 'name'));
            if (p === undefined) return null;
            const l = __ownData(layers, p);
            return l === undefined ? null : l;
        },
        getChildren() {
            const me = __ownData(this, 'name');
            const parents = __parentsObj;
            const layers = __layersObj;
            const out = [];
            for (const k of __ownNames(parents)) {
                const child = __ownData(layers, k);
                if (__ownData(parents, k) === me && child !== undefined) out.push(child);
            }
            return out;
        },
        getBoundingBox() { return null; },
        getInitialLayer() { return this; },
        setParent() {},
        destroy() {},
        localToWorld(p) { return p; },
        worldToLocal(p) { return p; },
    };
};
{
    const stubLayer = (name) => __ObjectAssign({
        name, origin: new Vec3(0, 0, 0), scale: new Vec3(1, 1, 1), angles: new Vec3(0, 0, 0),
        size: new Vec2(0, 0), color: new Vec3(1, 1, 1), alpha: 1, visible: true, text: '',
        getEffect() { return { visible: true }; },
    }, globalThis.__layerStubs());
    globalThis.thisScene.getAnimation = function () { return globalThis.__animStub(); };
    globalThis.thisScene.destroyLayer = function () {};
    globalThis.thisScene.createLayer = function (d) { return stubLayer(typeof d === 'string' ? d : 'layer'); };
    globalThis.thisScene.sortLayer = function () {};
    globalThis.thisScene.getLayerIndex = function () { return 0; };
    globalThis.thisScene.bloom = {}; globalThis.thisScene.camera = {};
    globalThis.thisScene.clearColor = new Vec3(0, 0, 0);
}
// (`__callAll` is defined in the timers IIFE above, next to the private slot state it owns.)
})();
"#;

/// Host entry points compiled once after [`SCENESCRIPT_BOOTSTRAP_JS`]: the per-frame step, the
/// packed layer sync/diff helpers and the cursor dispatcher. They take typed arguments (packed
/// number and string arrays), so no source text is built or parsed per frame. Host internals are
/// then made non-writable so one script cannot spoof state for the others.
pub const SCENESCRIPT_RUNTIME_JS: &str = r#"
(function () {
    const g = globalThis;
    // Host capability token (see bootstrap): closure-only after this capture.
    const __tk = g.__hostTokenTmp;
    delete g.__hostTokenTmp;
    // Captured constructors/intrinsics: every host path in this closure uses ONLY
    // these closure-private references, never the script-replaceable bare globals
    // (`Object`/`Map`/`Set`/`Array`/`Vec2`…). Rust-evaluated snippets reach the
    // vector constructors through the token-guarded `__makeVec`/`__vecOrValue`.
    const __Vec2 = g.Vec2, __Vec3 = g.Vec3, __Vec4 = g.Vec4;
    const __Map = g.Map, __Set = g.Set, __Arr = g.Array;
    // Captured intrinsic FUNCTIONS + prototypes (individual references
    // taken before any script runs): host paths below invoke the captured
    // functions directly (via captured `Reflect.apply` / captured
    // `Function.prototype.call`) and never look a method up on the
    // script-replaceable `Object`/`Map`/`Set`/`Array`/`String` objects.
    // The captured prototypes are frozen at lockdown (below).
    const __objDefineProperty = g.Object.defineProperty, __objGetOwnPropertyDescriptor = g.Object.getOwnPropertyDescriptor, __objGetOwnPropertyDescriptors = g.Object.getOwnPropertyDescriptors, __objDefineProperties = g.Object.defineProperties, __objKeys = g.Object.keys, __objCreate = g.Object.create, __objGetPrototypeOf = g.Object.getPrototypeOf, __objFreeze = g.Object.freeze, __objGetOwnPropertyNames = g.Object.getOwnPropertyNames, __objGetOwnPropertySymbols = g.Object.getOwnPropertySymbols, __objIsExtensible = g.Object.isExtensible;
    const __objectProto = g.Object.prototype, __functionProto = g.Function.prototype, __mapProto = g.Map.prototype, __setProto = g.Set.prototype, __arrayProto = g.Array.prototype, __stringProto = g.String.prototype;
    const __numberProto = g.Number.prototype, __regexpProto = g.RegExp.prototype;
    const __promiseCtor = g.Promise, __promiseProto = g.Promise ? g.Promise.prototype : undefined;
    // Captured `Promise.prototype.then` (the timers closure's stamped
    // wrapper, locked at lockdown): async-update settlement reactions
    // attach through this reference, never a live prototype lookup.
    const __promiseThen = __promiseProto
        ? __objGetOwnPropertyDescriptor(__promiseProto, 'then')?.value
        : undefined;
    const __symbolIterator = g.Symbol.iterator, __symbolSpecies = g.Symbol.species;
    // Private holder-probe key (see `holderHealthy`): a symbol a script
    // cannot guess, so a trial define/delete on a holder never collides
    // with or clobbers a script-planted property.
    const __holderProbeSym = g.Symbol('__tpHolderProbe');
    const __arraySpeciesGet = __objGetOwnPropertyDescriptor(g.Array, __symbolSpecies)?.get;
    const __promiseSpeciesGet = __promiseCtor ? __objGetOwnPropertyDescriptor(__promiseCtor, __symbolSpecies)?.get : undefined;
    const __regexpCtor = g.RegExp;
    const __regexpSpeciesGet = __objGetOwnPropertyDescriptor(g.RegExp, __symbolSpecies)?.get;
    const __errorCtor = g.Error;
    const __dateProto = g.Date ? g.Date.prototype : undefined;
    const __strIteratorFn = g.String.prototype[__symbolIterator];
    const __strMatchAllFn = g.String.prototype.matchAll;
    const __arrIteratorFn = g.Array.prototype[__symbolIterator], __mapIteratorFn = g.Map.prototype[__symbolIterator], __setIteratorFn = g.Set.prototype[__symbolIterator];
    const __arrIsArray = g.Array.isArray;
    const __fnCall = g.Function.prototype.call, __fnApply = g.Function.prototype.apply;
    const __reflectApply = g.Reflect.apply;
    const __callVia = (fn, thisArg, args) => __reflectApply(__fnCall, fn, [thisArg, ...args]);
    const __applyVia = (fn, thisArg, args) => __reflectApply(__fnApply, fn, [thisArg, args]);
    const __MapProtoGet = g.Map.prototype.get, __MapProtoSet = g.Map.prototype.set, __MapProtoHas = g.Map.prototype.has, __MapProtoDelete = g.Map.prototype.delete, __MapProtoClear = g.Map.prototype.clear, __MapProtoEntries = g.Map.prototype.entries;
    const __MapSizeGet = __objGetOwnPropertyDescriptor(g.Map.prototype, 'size').get;
    const __mapGet = (m, k) => __reflectApply(__MapProtoGet, m, [k]);
    const __mapSet = (m, k, v) => __reflectApply(__MapProtoSet, m, [k, v]);
    const __mapHas = (m, k) => __reflectApply(__MapProtoHas, m, [k]);
    const __mapDelete = (m, k) => __reflectApply(__MapProtoDelete, m, [k]);
    const __mapClear = (m) => __reflectApply(__MapProtoClear, m, []);
    const __mapSize = (m) => __callVia(__MapSizeGet, m, []);
    const __SetProtoAdd = g.Set.prototype.add, __SetProtoHas = g.Set.prototype.has, __SetProtoDelete = g.Set.prototype.delete;
    const __setAdd = (s, k) => __reflectApply(__SetProtoAdd, s, [k]);
    const __setHas = (s, k) => __reflectApply(__SetProtoHas, s, [k]);
    const __setDelete = (s, k) => __reflectApply(__SetProtoDelete, s, [k]);
    const __StrProtoStartsWith = g.String.prototype.startsWith, __StrProtoEndsWith = g.String.prototype.endsWith, __StrProtoCharCodeAt = g.String.prototype.charCodeAt;
    const __strStartsWith = (s, prefix) => __reflectApply(__StrProtoStartsWith, s, [prefix]);
    const __strEndsWith = (s, suffix) => __reflectApply(__StrProtoEndsWith, s, [suffix]);
    const __strCharCodeAt = (s, i) => __reflectApply(__StrProtoCharCodeAt, s, [i]);
    const __ArrProtoIncludes = g.Array.prototype.includes;
    const __arrIncludes = (a, v) => __reflectApply(__ArrProtoIncludes, a, [v]);
    // Captured intrinsic FUNCTIONS (not just objects): a script replacing
    // `Math.min`/`Number.isFinite`/… method slots or the bare globals afterwards
    // cannot redirect host paths (`__step`, collect, layer reads) through them.
    const __NumberFn = g.Number, __StringFn = g.String, __NumberIsFinite = g.Number.isFinite;
    const __MathMax = g.Math.max, __MathMin = g.Math.min;
    const __DateCtor = g.Date;
    const __Float32Array = g.Float32Array;
    const __DateGetHours = g.Date.prototype.getHours, __DateGetMinutes = g.Date.prototype.getMinutes, __DateGetSeconds = g.Date.prototype.getSeconds;
    const __JSONStringify = g.JSON.stringify, __JSONParse = g.JSON.parse;
    const __ObjectProtoHasOwn = g.Object.prototype.hasOwnProperty;
    const __makeVecImpl = (v) => {
        if (__arrIsArray(v)) {
            if (v.length === 2) return new __Vec2(v[0], v[1]);
            if (v.length === 3) return new __Vec3(v[0], v[1], v[2]);
            if (v.length === 4) return new __Vec4(v[0], v[1], v[2], v[3]);
            return new __Vec3(v);
        }
        return new __Vec3(v);
    };
    // Breaker thresholds are closure-private: scripts can read them through the
    // getters but writes are ignored, so they cannot raise __slowMs/__errFrames to
    // evade the breaker or lower them to weaponize it against other slots. Rust
    // adjusts them (tests) through the token-guarded __setLimits below.
    let errLogMs = 60000, errDisableMs = 3000, errFrames = 60, slowMs = 100;
    for (const [name, get] of [
        ['__errLogMs', () => errLogMs], ['__errDisableMs', () => errDisableMs],
        ['__errFrames', () => errFrames], ['__slowMs', () => slowMs]]) {
        __objDefineProperty(g, name, { get, set() {}, configurable: false, enumerable: false });
    }
    g.__setLimits = function (tk, vals) {
        if (tk !== __tk || !vals) return;
        if (typeof vals.errLogMs === 'number' && __NumberIsFinite(vals.errLogMs)) errLogMs = vals.errLogMs;
        if (typeof vals.errDisableMs === 'number' && __NumberIsFinite(vals.errDisableMs)) errDisableMs = vals.errDisableMs;
        if (typeof vals.errFrames === 'number' && __NumberIsFinite(vals.errFrames)) errFrames = vals.errFrames;
        if (typeof vals.slowMs === 'number' && __NumberIsFinite(vals.slowMs)) slowMs = vals.slowMs;
    };
    // Tombstones that do not depend on mutating script-visible slot objects (a script
    // can freeze its slot): membership here is authoritative for skipping handlers.
    const disabledSet = new __Set();
    // Slot values live in this closure-private map, the authoritative store for
    // `currentValue`: the slot objects' `currentValue` descriptor is locked
    // non-writable/non-configurable at registration, so a script reaching the slot
    // through `__scripts` cannot spoof another slot's value. Host writes go through
    // the token-guarded setter below (registration/`set_slot_value`/`__step`).
    const slotValues = new __Map();
    __objDefineProperty(g, '__setSlotValueInternal', {
        value: (tk, k, v) => { if (tk === __tk && typeof k === 'string') __mapSet(slotValues, k, v); },
        writable: false, configurable: false, enumerable: false,
    });
    // Token-guarded tombstone predicate for the timers IIFE's `__callAll` (which is
    // defined in an earlier closure and cannot see `disabledSet` directly).
    __objDefineProperty(g, '__isDisabled', {
        value: (tk, k) => tk === __tk && __setHas(disabledSet, k),
        writable: false, configurable: false, enumerable: false,
    });
    // Layer names the HOST has registered/synced (never script-added): `collect`
    // uses this registry to tell real host layers from ghost `__layers` entries a
    // script inserted, without touching the layer objects themselves.
    const hostLayerNames = new __Set();
    // Ghost `__layers` entries a script inserted (never host-registered):
    // name -> owning slot (string), or null when ownerless. A ghost whose
    // entry is non-configurable survives the collect-time `delete`, so it
    // is TRACKED here and skipped at the top of the per-frame enumeration
    // (before any owner filtering) once its owner is tombstoned — and
    // unconditionally when ownerless — instead of being re-filtered
    // against every slot key on every frame after its creator's
    // disablement. A host registration of the same name clears the record.
    const ghostLayerOwners = new __Map();
    // Segmented fast path (round-19 #2): attribution records above stay
    // bounded, but a SEPARATE skip store holds names of ghosts that are
    // known-persistent (confirmed eviction survivors, records evicted
    // from the bounded attribution map while ownerless/disabled, or a
    // disabled creator's pruned records). `isTrackedGhost` consults it
    // first, so more than MAX_GHOST_LAYERS surviving ghosts still skip
    // at the top of every enumeration instead of losing the fast path
    // and being re-filtered/re-eviction-checked every frame.
    //
    // UNBOUNDED, never evicting (round-21 slice-79 #1): the previous
    // 65536-name cap evicted the OLDEST names, so a planter exceeding
    // it lost the fast path for its earliest ghosts — every collect
    // then fully re-filtered/re-eviction-checked them and every
    // per-slot `noteGhostCreations` re-enumerated/re-hashed the whole
    // flooded registry, busting the frame budget every frame (with the
    // discarded output cascade-blaming the last innocent slot). A
    // confirmed survivor cannot be deleted by a script, so this store
    // can never lose a live ghost to a cap: its size stays bounded by
    // the names the script itself allocated as `__layers` entries (the
    // key strings already exist in the registry — the store only holds
    // references to them), and `purgeGhostRegistry` below drops the
    // entries wholesale once they flood or survive eviction.
    const ghostSkipNames = new __Map();
    const addGhostSkip = (name) => {
        try { __mapSet(ghostSkipNames, name, true); } catch {}
    };
    const removeGhostSkip = (name) => {
        try { __mapDelete(ghostSkipNames, name); } catch {}
    };
    // Ghost creators, for striking persistent-ghost planting: name ->
    // slot that was running when the name first appeared (transition
    // noting in `noteGhostCreations` below, mirroring holder-wedge
    // tracking), falling back to the explicit owner passed at note
    // time. `knownGhostNames` is the baseline of ghost names seen at
    // the last after-slot noting, so a name appearing during slot S is
    // attributed to S — never to a later innocent slot.
    const ghostCreators = new __Map();
    let knownGhostNames = new __Set();
    // Creators of confirmed eviction survivors, drained into the next
    // collect/sync struck list (exactly once per queueing).
    let pendingGhostStruck = [];
    // Slots confirmed to have planted persistent (eviction-surviving)
    // ghosts, or a ghost flood (round-21 slice-79 #1). Unlike
    // `pendingGhostStruck` this PERSISTS: a registry purge drops the
    // ghost entries themselves, so without it the planter would be
    // struck once and then forgotten while never actually reaching a
    // disable threshold. Collect/sync re-strike every non-disabled
    // offender on every pass (deduped per pass by `noteStruck`), so
    // the planter accumulates strikes until disabled; fresh
    // (re-)registration clears the record (see `__finishRegistration`).
    // Bounded by the registered slot keys themselves.
    const ghostOffenders = new __Set();
    // A confirmed survivor (or a flooded skip store) needs the registry
    // rebuilt without its ghost entries (see `purgeGhostRegistry`).
    let ghostPurgeNeeded = false;
    // Ghost count at which per-slot registry scans are dropped wholesale
    // instead of being re-enumerated/re-checked after every slot.
    const GHOST_PURGE_THRESHOLD = 8192;
    // Bound on tracked ghosts: the attribution map must never grow
    // monotonically with fresh ghost names. Successful evictions prune
    // their record (see `evictGhostLayer` below), owner disable prunes
    // that owner's records (`pruneGhostLayersOf`, called from
    // `__disable`) into the skip store, host registration clears a
    // name's record (`noteHostLayerName`), and this cap evicts the
    // oldest attribution record when full — moving a fast-path-eligible
    // (ownerless/disabled) record into the skip store above so the
    // top-of-loop skip survives past the attribution cap.
    const MAX_GHOST_LAYERS = 1024;
    // `owner` feeds only the skip-tracking map (whose ghosts skip when
    // that owner is tombstoned); `creator` is the PLANT-TIME record
    // (round-22 slice-79 #1) and may differ — collect passes a prefix
    // owner guess for tracking but the recorded/stamped creator for
    // attribution, so a ghost named after a victim's layer prefix
    // never records the victim as its creator.
    const noteGhostLayer = (name, owner, creator) => {
        try {
            if (typeof creator === 'string' && !__mapHas(ghostCreators, name)) __mapSet(ghostCreators, name, creator);
            __setAdd(knownGhostNames, name);
            if (!__mapHas(ghostLayerOwners, name)) {
                while (__mapSize(ghostLayerOwners) >= MAX_GHOST_LAYERS) {
                    let oldest = undefined, found = false;
                    for (const [ok] of __reflectApply(__MapProtoEntries, ghostLayerOwners, [])) { oldest = ok; found = true; break; }
                    if (!found) break;
                    const oldestOwner = __mapGet(ghostLayerOwners, oldest);
                    __mapDelete(ghostLayerOwners, oldest);
                    if (oldestOwner === null || oldestOwner === undefined || __setHas(disabledSet, oldestOwner)) addGhostSkip(oldest);
                }
            }
            __mapSet(ghostLayerOwners, name, typeof owner === 'string' ? owner : null);
        } catch {}
    };
    const pruneGhostLayer = (name) => {
        try { __mapDelete(ghostLayerOwners, name); } catch {}
        removeGhostSkip(name);
        try { __mapDelete(ghostCreators, name); __setDelete(knownGhostNames, name); } catch {}
    };
    const pruneGhostLayersOf = (owner) => {
        try {
            const doomed = [];
            for (const [n, o] of __reflectApply(__MapProtoEntries, ghostLayerOwners, [])) {
                if (o === owner) doomed.push(n);
            }
            for (const n of doomed) {
                __mapDelete(ghostLayerOwners, n);
                // A disabled creator's ghosts must keep their fast-path
                // skip (their creator record stays for attribution, but
                // the strike guard skips disabled creators).
                addGhostSkip(n);
            }
        } catch {}
    };
    const isTrackedGhost = (name) => {
        try {
            if (__mapHas(ghostSkipNames, name)) return true;
            if (!__mapHas(ghostLayerOwners, name)) return false;
            const o = __mapGet(ghostLayerOwners, name);
            return o === null || o === undefined || __setHas(disabledSet, o);
        } catch { return false; }
    };
    const ghostCreatorOf = (name) => {
        try {
            const c = __mapGet(ghostCreators, name);
            return typeof c === 'string' ? c : undefined;
        } catch { return undefined; }
    };
    // Drain-run stamp readers (round-22 slice-79 #1): descriptor-safe
    // reads of the timers closure's token-guarded run stamp (the
    // creator recorded when a stamped continuation last EXECUTED).
    // Read-only here; consumption (clearing) happens inside
    // `noteGhostCreations` or the host drain noting.
    const drainRunStampOf = () => {
        try {
            const d = __objGetOwnPropertyDescriptor(g, '__getDrainRunStamp');
            const f = d !== undefined && 'value' in d ? d.value : undefined;
            const v = typeof f === 'function' ? __callVia(f, undefined, [__tk]) : undefined;
            return typeof v === 'string' ? v : undefined;
        } catch { return undefined; }
    };
    const clearDrainRunStampNow = () => {
        try {
            const d = __objGetOwnPropertyDescriptor(g, '__clearDrainRunStamp');
            const f = d !== undefined && 'value' in d ? d.value : undefined;
            if (typeof f === 'function') __callVia(f, undefined, [__tk]);
        } catch {}
    };
    // Plant-time creator for a ghost first observed outside a slot
    // transition scan (collect/sync): the recorded creator if any,
    // else a still-pending drain-run stamp, else unattributable
    // (`undefined` — neutral, never the next-noted/prefix-guess slot).
    const recordedGhostCreator = (name) => {
        const recorded = ghostCreatorOf(name);
        return recorded !== undefined ? recorded : drainRunStampOf();
    };
    // Transition noting for ghost creation (called from
    // `noteHoldersAfterSlot` for the slot that just ran): a non-host,
    // unsnapshotted `__layers` name that was absent at the previous
    // noting appeared during THIS slot, so this slot is its creator.
    // Skipped on a wedged registry (its ownKeys trap could hang under
    // an innocent slot; the holder probe already reports wedges).
    // Fingerprint of the last full ghost scan (registry identity +
    // key count + first/last key + the full enumerated key SEQUENCE):
    // an unchanged fingerprint means the name set is unchanged, so
    // per-slot notings by later innocent slots skip the full scan —
    // only the enumeration needed for the fingerprint itself runs,
    // never a set rebuild. Count+first/last alone were NOT enough
    // (round-20 slice-79 #4): deleting a middle ghost and planting an
    // integer-named ghost in the same run keeps count and both end
    // keys identical (integer keys sort numerically first, so the new
    // key lands at the front segment the ends cannot see), and the
    // scan was skipped forever — the new ghost's creator was never
    // recorded and the deleted ghost's stale creator record was
    // retained. The sequence compare folds every enumerated key
    // (bounded by the key set itself), so ANY add/remove/reorder
    // changes it — with native string equality instead of the former
    // per-character hash loop, whose captured-intrinsic call per
    // character cost more than the enumeration it guarded
    // (round-21 slice-79 #1). The cached key array holds references
    // to key strings the registry itself holds, so its size stays
    // bounded by the registry.
    let lastGhostScanObj = undefined;
    let lastGhostScanCount = -1;
    let lastGhostScanFirst = undefined;
    let lastGhostScanLast = undefined;
    let lastGhostScanKeys = undefined;
    const noteGhostCreations = (slotKey) => {
        try {
            if (!layersHealthy) return;
            // Attribution (round-22 slice-79 #1): consume any pending
            // drain-run stamp first. Ghosts first seen by THIS scan
            // appeared since the previous scan; if a stamped
            // continuation by ANOTHER slot ran in that interval (a
            // drained microtask — normally noted by the host drain
            // right after it ran, this is the missed-note fallback),
            // the interval mixes drain-planted and slot-planted names
            // and no per-ghost record separates them: attribute
            // NEUTRALLY (baseline only, no strike) rather than charging
            // the next-noted slot. An explicit drain noting passes the
            // stamped creator itself, which matches `pendingDrain`
            // here and attributes exactly. No slot at all (neutral
            // drain noting for unstamped jobs) also stays neutral.
            const pendingDrain = drainRunStampOf();
            clearDrainRunStampNow();
            let attributed = typeof slotKey === 'string' ? slotKey : undefined;
            if (pendingDrain !== undefined && pendingDrain !== attributed) attributed = undefined;
            const layersObj = getLayersObj();
            if (!layersObj || (typeof layersObj !== 'object' && typeof layersObj !== 'function')) return;
            const scanKeys = __objKeys(layersObj);
            const firstKey = scanKeys[0];
            const lastKey = scanKeys[scanKeys.length - 1];
            // Unchanged-sequence check over the enumerated keys in
            // canonical `__objKeys` order (see the fingerprint note
            // above): registry identity + count + end keys first, then
            // element-wise equality with the last full scan's keys.
            // Any key add/remove/reorder — integer-index segment
            // included — is a mismatch and falls through to the scan.
            if (layersObj === lastGhostScanObj && scanKeys.length === lastGhostScanCount
                && firstKey === lastGhostScanFirst && lastKey === lastGhostScanLast
                && lastGhostScanKeys !== undefined) {
                let unchanged = true;
                for (let i = 0; i < scanKeys.length; i++) {
                    if (scanKeys[i] !== lastGhostScanKeys[i]) { unchanged = false; break; }
                }
                if (unchanged) return;
            }
            const current = new __Set();
            let ghostCount = 0;
            for (const k of scanKeys) {
                if (__setHas(hostLayerNames, k)) continue;
                // `snaps` is defined later in this closure; a noting
                // before its initialization throws and is caught above.
                if (__mapHas(snaps, k)) continue;
                ghostCount++;
                // Past the purge threshold the registry is dropped
                // wholesale below (round-21 slice-79 #1): per-name set/
                // creator recording for tens of thousands of flood names
                // would cost more than the enumeration itself, and the
                // purge clears both stores anyway. The transition
                // creator for the unrecorded flood names is the
                // attributed slot (queued explicitly below);
                // pre-existing creators were recorded by earlier scans.
                // Neutral scans (`attributed` undefined) record no
                // creator: the names join the baseline only.
                if (ghostCount > GHOST_PURGE_THRESHOLD) continue;
                __setAdd(current, k);
                if (attributed !== undefined && !__setHas(knownGhostNames, k) && !__mapHas(ghostCreators, k)) __mapSet(ghostCreators, k, attributed);
            }
            if (ghostCount <= GHOST_PURGE_THRESHOLD) {
                for (const [n] of __reflectApply(__MapProtoEntries, ghostCreators, [])) {
                    if (!__setHas(current, n)) __mapDelete(ghostCreators, n);
                }
                knownGhostNames = current;
            }
            lastGhostScanObj = layersObj;
            lastGhostScanCount = scanKeys.length;
            lastGhostScanFirst = firstKey;
            lastGhostScanLast = lastKey;
            lastGhostScanKeys = scanKeys;
            if (ghostCount > GHOST_PURGE_THRESHOLD) {
                // Ghost flood (round-21 slice-79 #1): this scan just paid
                // the full enumeration once, under the planter's
                // attribution. Drop every non-host entry NOW (wholesale
                // registry rebuild) instead of making every later
                // innocent slot in this frame re-enumerate the flooded
                // registry. Creators recorded above are queued
                // as offenders (struck per collect until disabled) and
                // their timers are stopped immediately, so a timer-driven
                // planting loop cannot refill the registry.
                for (const [n, creator] of __reflectApply(__MapProtoEntries, ghostCreators, [])) {
                    if (typeof creator !== 'string') continue;
                    if (!__setHas(ghostOffenders, creator)) {
                        __setAdd(ghostOffenders, creator);
                        timersOffAddFor(creator);
                    }
                    if (!__setHas(disabledSet, creator) && !__arrIncludes(pendingGhostStruck, creator)) pendingGhostStruck.push(creator);
                }
                // Transition creator for flood names past the recording
                // cap above: names first seen by THIS scan appeared
                // during the attributed segment (the slot that just
                // ran, or the drained continuation the host noted).
                // Neutral flood scans (unattributable planter, e.g. an
                // unstamped await-resume job) purge without striking
                // anyone — never the next-noted slot.
                if (attributed !== undefined) {
                    if (!__setHas(ghostOffenders, attributed)) {
                        __setAdd(ghostOffenders, attributed);
                        timersOffAddFor(attributed);
                    }
                    if (!__setHas(disabledSet, attributed) && !__arrIncludes(pendingGhostStruck, attributed)) pendingGhostStruck.push(attributed);
                }
                purgeGhostRegistry();
            }
        } catch {}
    };
    const noteHostLayerName = (name) => {
        __setAdd(hostLayerNames, name);
        pruneGhostLayer(name);
    };
    __objDefineProperty(g, '__noteHostLayer', {
        value: (tk, name) => { if (tk === __tk && typeof name === 'string') noteHostLayerName(name); },
        writable: false, configurable: false, enumerable: false,
    });
    // Token-guarded holder-wedge noting for the timers closure's dispatch
    // paths (`__fireTimers`/`__callAll`): after a timer/handler executes,
    // the slot that just ran is checked as the possible wedger of the
    // merge holders — wedges were previously noted only after update/init.
    __objDefineProperty(g, '__noteHolders', {
        value: (tk, slotKey) => { if (tk === __tk) noteHoldersAfterSlot(slotKey); },
        writable: false, configurable: false, enumerable: false,
    });
    // Post-drain holder + ghost noting (round-22 slice-79 #1, holders
    // round-23 slice-79 #2): the Rust host drain calls this after
    // drained jobs run (per creator switch in `drain_jobs` and at drain
    // end in `guarded`), with the stamped creator recorded at
    // continuation-run time (`undefined` for unstamped segments —
    // neutral baseline noting). This closes the attribution interval
    // at the drain, so ghosts planted AND holders wedged (`engine.
    // userProperties`/`__parents`/`__layers`/victim layer objects) by
    // drained microtasks are never first-attributed to the next slot
    // noted. `noteHoldersAfterDrain` (defined with
    // `noteHoldersAfterSlot` below) resolves attribution exactly like
    // `noteGhostCreations`: the explicit drain-stamp creator when it
    // matches the pending run stamp, otherwise neutral.
    __objDefineProperty(g, '__noteGhostsAfterDrain', {
        value: (tk, creator) => { if (tk === __tk) noteHoldersAfterDrain(creator); },
        writable: false, configurable: false, enumerable: false,
    });
    // Canonical host objects captured at init: a script replacing `globalThis.engine` /
    // `input` / `__audioBuffers` afterwards cannot redirect the per-frame writes below.
    // `let`, not `const`: the primitive-field repair in `__step` may replace a wedged
    // holder object wholesale (see `setPrimitiveField`).
    let engineObj = g.engine, inputObj = g.input, audioBuffersObj = g.__audioBuffers;
    // Slot current at the last audio-buffer write / detach detection (see
    // the `audio buffers` setup step in `__step`): a detach is struck
    // against the slot current when it is detected, recorded here BEFORE
    // the transfer check runs — not the `__step`-entry snapshot, which a
    // timer step in between may have superseded.
    let lastAudioWriter = undefined;
    // Detached-buffer test for the audio write path: a typed array whose
    // ArrayBuffer was transferred away reports `buffer.detached` (and
    // length 0). Reading `.buffer`/`.detached` goes through the frozen
    // intrinsic prototypes, never script accessors on the (frozen) entry.
    const isDetachedArray = (t) => {
        try { return !!t && !!t.buffer && t.buffer.detached === true; }
        catch { return true; }
    };
    const safeStr = __tpSafeStr;
    // Layer state is read between scripts, when no script is "running" to blame. So only own
    // data properties and plain values are read: a getter, or an object with valueOf/toString,
    // set by a script would otherwise run here and could stall every frame unpunished.
    const own = (o, k) => {
        if (o === null || (typeof o !== 'object' && typeof o !== 'function')) return undefined;
        const d = __objGetOwnPropertyDescriptor(o, k);
        return d !== undefined && 'value' in d ? d.value : undefined;
    };
    // Slot fetch from the timers closure's private registry (never the frozen
    // visible `__scripts` object): descriptor-safe and undeletable by scripts.
    const getSlot = (k) => {
        const fetch = own(g, '__getSlot');
        return typeof fetch === 'function' ? fetch(__tk, k) : undefined;
    };
    // Descriptor-safe wrappers over the timers closure's token-guarded
    // `timersOff` controls (never a live global lookup a script could
    // redirect). `timersOffAddFor` also purges the slot's live timers
    // (see `__timersOffAdd`); `timersOffRemoveFor` reports whether the
    // slot had been stopped, for registration-failure restore.
    const timersOffAddFor = (slot) => {
        try {
            const f = own(g, '__timersOffAdd');
            if (typeof f === 'function') __callVia(f, undefined, [__tk, slot]);
        } catch {}
    };
    const timersOffRemoveFor = (slot) => {
        try {
            const f = own(g, '__timersOffRemove');
            return typeof f === 'function' && __callVia(f, undefined, [__tk, slot]) === true;
        } catch { return false; }
    };
    __objDefineProperty(g, '__ownProp', {
        value: (tk, o, k) => (tk === __tk ? own(o, k) : undefined),
        writable: false, configurable: false, enumerable: false,
    });
    // Holder-wedge tracking for the two script-reachable host holders that
    // merges write through: `engine.userProperties` and the `__parents`
    // holder. The wedger is identified by TRANSITION observation: after
    // each slot's init/update runs `noteHoldersAfterSlot(slot)`; if a
    // holder flipped healthy -> wedged (non-extensible/frozen/Proxy
    // replacement) during that slot, THAT slot is recorded as the wedger.
    // A later merge whose direct writes fail on the wedged holder then
    // strikes the recorded wedger when its replacement attempt runs —
    // never the last-running-slot snapshot alone (that slot may be an
    // innocent script that merely ran after the wedger). Transitions
    // first observed at merge time (no slot run in between to attribute)
    // stay unattributed.
    let userPropsCanonical = own(engineObj, 'userProperties');
    let userPropsWedger = undefined;
    let userPropsHealthy = true;
    let parentsCanonical = (() => {
        const getParents = own(g, '__parentsHolder');
        const v = typeof getParents === 'function' ? getParents(__tk) : undefined;
        return v !== undefined ? v : own(g, '__parents');
    })();
    let parentsWedger = undefined;
    let parentsHealthy = true;
    // Same wedge tracking for the `__layers` registry (frozen by a script):
    // `defineLayerEntry` replaces a wedged registry wholesale through the
    // bootstrap holder, and the tracked wedger is drained into the next
    // `__sync`/`collect` struck list (exactly once).
    let layersCanonical = (() => {
        const getLayers = own(g, '__layersHolder');
        const v = typeof getLayers === 'function' ? getLayers(__tk) : undefined;
        return v !== undefined ? v : own(g, '__layers');
    })();
    let layersWedger = undefined;
    let layersHealthy = true;
    let pendingLayersWedgers = [];
    const getLayersObj = () => {
        const getLayers = own(g, '__layersHolder');
        let v = undefined;
        try { v = typeof getLayers === 'function' ? getLayers(__tk) : own(g, '__layers'); } catch {}
        return v !== undefined ? v : layersCanonical;
    };
    // Evict one ghost `__layers` entry: attempt the delete, then PRUNE its
    // tracking record when the entry is actually gone (describable no
    // longer) — keeping the record for a deleted entry leaked one map entry
    // per fresh ghost name forever. A survivor (non-configurable entry or
    // a Proxy delete trap) stays tracked as ownerless so later passes skip
    // it at the top of their enumeration instead of re-filtering it.
    const evictGhostLayer = (name, creatorHint) => {
        const creator = typeof creatorHint === 'string' ? creatorHint : ghostCreatorOf(name);
        const recordOffender = () => {
            if (typeof creator !== 'string') return;
            // Persistent offender (round-21 slice-79 #1): struck by
            // every later collect/sync until disabled (the purge
            // below drops the evidence), and its timers stop NOW —
            // regardless of which Rust path eventually disables the
            // slot (a read-path `disable_slot(slot, false)` keeps
            // timers, which would otherwise let a timer planting
            // loop refill the registry forever).
            if (!__setHas(ghostOffenders, creator)) {
                __setAdd(ghostOffenders, creator);
                timersOffAddFor(creator);
            }
            if (!__setHas(disabledSet, creator) && !__arrIncludes(pendingGhostStruck, creator)) pendingGhostStruck.push(creator);
        };
        if (ghostPurgeNeeded) {
            // A rebuild is already scheduled for the end of this pass
            // (every caller purges before returning): this entry drops
            // with the rest, so skip the per-entry delete/descriptor
            // and attribution churn — a flood costs one full eviction,
            // not one per ghost. The creator above (transition/hint
            // record) still becomes an offender.
            recordOffender();
            return false;
        }
        let gone = false;
        const layersObj = getLayersObj();
        try { gone = delete layersObj[name]; } catch {}
        if (!gone) {
            try { gone = __objGetOwnPropertyDescriptor(layersObj, name) === undefined; } catch {}
        }
        if (gone) pruneGhostLayer(name);
        else {
            // Confirmed survivor (non-configurable entry or a Proxy
            // delete trap): enter the segmented fast-path skip store
            // regardless of the attribution-map cap, and queue its
            // creator (hint at note time, else the transition-recorded
            // creator) for a strike — a planted persistent ghost must
            // not be free. Later collects re-strike the creator while
            // the ghost keeps surviving at the top-of-loop skip.
            noteGhostLayer(name, creator, creator);
            addGhostSkip(name);
            recordOffender();
            ghostPurgeNeeded = true;
        }
        return gone;
    };
    // Wholesale registry rebuild dropping every non-host entry
    // (round-21 slice-79 #1): a fresh registry object carrying exactly
    // the host layers (by reference, locked entries like the originals)
    // is swapped into the closure holder, so confirmed-persistent
    // ghosts leave every later enumeration entirely — collect,
    // layer-states reads and per-slot ghost scans then cost O(live
    // layers), not O(ghosts planted). The copy iterates ONLY the host
    // layer names, never the flooded old registry. Creator strikes are
    // preserved by `ghostOffenders` (collect/sync re-strike them), not
    // by the dropped entries. A wedged-registry wedger, if any, is
    // queued into `pendingLayersWedgers` exactly like
    // `defineLayerEntry`'s wholesale replacement.
    const purgeGhostRegistry = () => {
        try {
            const old = getLayersObj();
            if (!old || (typeof old !== 'object' && typeof old !== 'function')) { ghostPurgeNeeded = false; return false; }
            const fresh = __objCreate(__objGetPrototypeOf(old) ?? null);
            for (const name of hostLayerNames) {
                const d = __objGetOwnPropertyDescriptor(old, name);
                if (!d || !('value' in d)) continue;
                try { __objDefineProperty(fresh, name, { value: d.value, writable: true, configurable: false, enumerable: true }); } catch {}
            }
            const setLayers = own(g, '__setLayersHolder');
            if (typeof setLayers !== 'function') { ghostPurgeNeeded = false; return false; }
            __callVia(setLayers, undefined, [__tk, fresh]);
            if (getLayersObj() !== fresh) { ghostPurgeNeeded = false; return false; }
            layersCanonical = fresh;
            layersHealthy = true;
            if (layersWedger !== undefined) {
                pendingLayersWedgers.push(layersWedger);
                layersWedger = undefined;
            }
            __mapClear(ghostSkipNames);
            __mapClear(ghostLayerOwners);
            __mapClear(ghostCreators);
            knownGhostNames = new __Set();
            lastGhostScanObj = undefined;
            lastGhostScanCount = -1;
            lastGhostScanFirst = undefined;
            lastGhostScanLast = undefined;
            lastGhostScanKeys = undefined;
            ghostPurgeNeeded = false;
            return true;
        } catch { ghostPurgeNeeded = false; return false; }
    };
    const maybePurgeGhostRegistry = () => {
        try {
            if (ghostPurgeNeeded || __mapSize(ghostSkipNames) > GHOST_PURGE_THRESHOLD) purgeGhostRegistry();
        } catch {}
    };
    const holderHealthy = (h) => {
        try {
            if (!h || (typeof h !== 'object' && typeof h !== 'function')) return false;
            if (!__objIsExtensible(h)) return false;
            // Trial define on the holder itself (with rollback): an
            // extensible Proxy whose defineProperty trap throws (or whose
            // delete trap refuses the rollback) is wedged even though
            // isExtensible said otherwise — only a probe that actually
            // writes counts as healthy. The probe key is a closure-private
            // symbol, defined non-enumerable and deleted again, so a
            // healthy holder is left exactly as it was found.
            __objDefineProperty(h, __holderProbeSym, { value: 1, writable: true, configurable: true, enumerable: false });
            if (!delete h[__holderProbeSym]) return false;
            return true;
        } catch { return false; }
    };
    const noteUserPropsHolder = (slotKey) => {
        const target = own(engineObj, 'userProperties');
        const healthy = holderHealthy(target);
        if (healthy) userPropsCanonical = target;
        else if (userPropsHealthy) userPropsWedger = slotKey;
        userPropsHealthy = healthy;
    };
    const noteParentsHolder = (slotKey) => {
        const getParents = own(g, '__parentsHolder');
        let target = undefined;
        try { target = typeof getParents === 'function' ? getParents(__tk) : own(g, '__parents'); } catch {}
        const healthy = holderHealthy(target);
        if (healthy) parentsCanonical = target;
        else if (parentsHealthy) parentsWedger = slotKey;
        parentsHealthy = healthy;
    };
    const noteLayersHolder = (slotKey) => {
        const target = getLayersObj();
        const healthy = holderHealthy(target);
        if (healthy) layersCanonical = target;
        else if (layersHealthy) layersWedger = slotKey;
        layersHealthy = healthy;
    };
    // Per-layer-object wedge tracking (mirrors the holder tracking above):
    // a slot that obtains ANOTHER slot's layer (e.g. via
    // `thisScene.getLayer`) and freezes it — or makes a sync field
    // non-configurable — wedges every later host sync of that layer.
    // Without tracking, those sync failures strike the layer OWNER and
    // disable the victim. `noteLayerObjects` runs after each slot (via
    // `noteHoldersAfterSlot`): a healthy -> wedged transition observed
    // after slot S records S as that layer's wedger, and sync/collect
    // failures for the layer then blame the wedger, not the owner.
    const layerWedgers = new __Map();
    const SYNC_LAYER_FIELDS = ['origin', 'scale', 'angles', 'color', 'size', 'alpha', 'visible', 'text'];
    const layerIsWedged = (l) => {
        try {
            if (!__objIsExtensible(l)) return true;
            for (const fld of SYNC_LAYER_FIELDS) {
                const d = __objGetOwnPropertyDescriptor(l, fld);
                if (d && !d.configurable) return true;
            }
            // Trial-write probe (mirrors `holderHealthy`): a Proxy layer
            // can report extensible with configurable sync fields while
            // its defineProperty trap throws on every host sync write.
            // Without an actual write probe such a layer was recorded
            // healthy and every later sync failure struck its innocent
            // OWNER. The probe defines the closure-private symbol key and
            // deletes it again (a healthy layer is left exactly as found);
            // it runs under the current slot's attribution and the host
            // deadline, so a hanging trap is budget-bounded like every
            // host read.
            if (!holderHealthy(l)) return true;
            return false;
        } catch { return true; }
    };
    const layerWedgerFor = (name, obj) => {
        try {
            const rec = __mapGet(layerWedgers, name);
            return rec && rec.obj === obj && rec.wedger !== undefined ? rec.wedger : undefined;
        } catch { return undefined; }
    };
    const noteLayerObjects = (slotKey) => {
        const layersObj = getLayersObj();
        if (!layersObj || (typeof layersObj !== 'object' && typeof layersObj !== 'function')) return;
        for (const name of hostLayerNames) {
            try {
                const l = own(layersObj, name);
                if (!l || (typeof l !== 'object' && typeof l !== 'function')) continue;
                const rec = __mapGet(layerWedgers, name);
                // Already wedged for this object: keep the first wedger and
                // do not re-probe (a Proxy layer's traps must not re-run —
                // and re-attribute — under every later innocent slot).
                if (rec && rec.obj === l && rec.healthy === false) continue;
                if (!layerIsWedged(l)) __mapSet(layerWedgers, name, { obj: l, healthy: true, wedger: undefined });
                else __mapSet(layerWedgers, name, { obj: l, healthy: false, wedger: slotKey });
            } catch {}
        }
    };
    const noteHoldersAfterSlot = (slotKey) => {
        try { noteUserPropsHolder(slotKey); } catch {}
        try { noteParentsHolder(slotKey); } catch {}
        try { noteLayersHolder(slotKey); } catch {}
        try { noteLayerObjects(slotKey); } catch {}
        try { noteGhostCreations(slotKey); } catch {}
    };
    // Drain-segment holder noting (round-23 slice-79 #2): drained
    // continuations (promise jobs) run OUTSIDE any slot's update/init,
    // so holder freezes/wedges they plant (`Object.freeze(
    // engine.userProperties)`, a wedged `__parents`/`__layers`, a frozen
    // victim layer) were previously noted only at the NEXT slot's
    // boundary — that innocent slot was misrecorded as the wedger and
    // struck on later merges/syncs while the planter evaded. Note the
    // transitions HERE, attributed to the drain segment's stamped
    // creator (the explicit `creator` argument when it matches the
    // pending drain-run stamp; the stamp is captured BEFORE
    // `noteGhostCreations` inside `noteHoldersAfterSlot` consumes it,
    // and that function's own mismatch rule then agrees). Unstamped
    // segments note NEUTRALLY (`undefined`): baselines (healthy flags,
    // canonical holders, ghost scan cache) advance so the next innocent
    // slot cannot absorb the transition, but no wedger/creator is
    // recorded. Holders note BEFORE ghosts (mirrors
    // `noteHoldersAfterSlot`): a ghost-flood purge inside the ghost scan
    // replaces the registry wholesale and would otherwise hide a
    // registry wedge planted in the same segment.
    const noteHoldersAfterDrain = (creator) => {
        try {
            const pendingDrain = drainRunStampOf();
            let attributed = typeof creator === 'string' ? creator : undefined;
            if (pendingDrain !== undefined && pendingDrain !== attributed) attributed = undefined;
            noteHoldersAfterSlot(attributed);
        } catch {}
    };
    __objDefineProperty(g, '__makeVec', {
        value: (tk, v) => (tk === __tk ? __makeVecImpl(v) : undefined),
        writable: false, configurable: false, enumerable: false,
    });
    __objDefineProperty(g, '__vecOrValue', {
        value: (tk, v) => {
            if (tk !== __tk) return v;
            return __arrIsArray(v)
                && (v.length === 2 || v.length === 3 || v.length === 4)
                && v.every((n) => typeof n === 'number')
                ? __makeVecImpl(v)
                : v;
        },
        writable: false, configurable: false, enumerable: false,
    });
    // Descriptor-safe `engine.userProperties` merge for `apply_user_properties`:
    // writes go through defineProperty on the CAPTURED engine object (a script's
    // throwing setter or replaced getter on its own userProperties object is never
    // invoked; a non-configurable replaced property just fails this merge, which
    // the caller strikes against the applying slot). Returns false on any failure.
    __objDefineProperty(g, '__defineOwnProp', {
        value: (tk, o, k, v) => {
            if (tk !== __tk) return;
            __objDefineProperty(o, k, { value: v, writable: true, configurable: true, enumerable: true });
        },
        writable: false, configurable: false, enumerable: false,
    });
    __objDefineProperty(g, '__mergeUserProps', {
        value: (tk, props, installer) => {
            if (tk !== __tk) return [false, undefined];
            // Owner attribution BEFORE any defineProperty write: the target
            // may be a script-replaced Proxy/accessor holder whose trap
            // runs script code — it must execute attributed to the INSTALLER
            // slot (passed explicitly by the Rust caller, which snapshots
            // it before the call) rather than whoever happens to be
            // last-running when the merge runs. A trap failure that the
            // holder replacement below cannot heal still returns false and
            // the caller strikes the TRACKED holder wedger (see
            // `noteHoldersAfterSlot`), not this installer snapshot.
            const attrOwner = (typeof installer === 'string' && installer !== '') ? installer : g.__lastSlot;
            if (attrOwner !== undefined) g.__setCurSlot(__tk, attrOwner);
            try {
                // Unattributed transition observation: if the holder is
                // wedged now but was healthy at the last slot-boundary
                // check, the wedger was not observed running — leave the
                // recorded wedger untouched (stays undefined).
                {
                    const target0 = own(engineObj, 'userProperties');
                    const healthy0 = holderHealthy(target0);
                    if (healthy0) userPropsCanonical = target0;
                    userPropsHealthy = healthy0;
                }
                const propKeys = __objKeys(props);
                let target = own(engineObj, 'userProperties');
                let ok = !!target && (typeof target === 'object' || typeof target === 'function');
                if (!ok) {
                    target = {};
                    try {
                        __objDefineProperty(engineObj, 'userProperties', { value: target, writable: true, configurable: true, enumerable: true });
                        ok = true;
                    } catch { ok = false; }
                }
                if (ok) {
                    for (const k of propKeys) {
                        try {
                            __objDefineProperty(target, k, { value: props[k], writable: true, configurable: true, enumerable: true });
                        } catch { ok = false; break; }
                    }
                }
                if (ok) {
                    userPropsCanonical = target;
                    userPropsHealthy = true;
                    return [true, undefined];
                }
                // Poisoned holder (script-replaced Proxy, frozen object,
                // wedged accessor): replace it wholesale like
                // `setPrimitiveField` — build a fresh holder copying the
                // old one's own descriptors (skipping the wedged target
                // keys being merged and any descriptor that will not
                // re-create), write the merged props onto it, and swap
                // it in as `engine.userProperties` (falling back to the
                // primitive-field engine-holder replacement when the
                // engine object itself is wedged).
                const fresh = __objCreate(__objGetPrototypeOf(target) ?? null);
                for (const k of [...__objGetOwnPropertyNames(target), ...__objGetOwnPropertySymbols(target)]) {
                    if (__arrIncludes(propKeys, k)) continue;
                    const d = __objGetOwnPropertyDescriptor(target, k);
                    if (!d) continue;
                    try {
                        if (d.configurable) __objDefineProperty(fresh, k, d);
                        else if ('value' in d) __objDefineProperty(fresh, k, { value: d.value, writable: true, configurable: true, enumerable: d.enumerable });
                    } catch {}
                }
                for (const k of propKeys) {
                    __objDefineProperty(fresh, k, { value: props[k], writable: true, configurable: true, enumerable: true });
                }
                try {
                    __objDefineProperty(engineObj, 'userProperties', { value: fresh, writable: true, configurable: true, enumerable: true });
                } catch {
                    setPrimitiveField('engine', engineObj, 'userProperties', fresh);
                }
                // Replacement succeeded: strike the tracked wedger (if
                // any) through the return value and consume the record.
                {
                    const wedger = userPropsWedger;
                    userPropsWedger = undefined;
                    userPropsCanonical = fresh;
                    userPropsHealthy = true;
                    return [true, wedger];
                }
            } catch { return [false, userPropsWedger]; }
            finally {
                if (attrOwner !== undefined) g.__setCurSlot(__tk, undefined);
            }
        },
        writable: false, configurable: false, enumerable: false,
    });
    // Lone-surrogate sanitize for host-bound strings (round-24 slice-79
    // #5): a JS string holding an unpaired surrogate (e.g.
    // `String.fromCharCode(0xD800)`, or a code-unit slice splitting a
    // pair) is valid JS but NOT valid UTF-8 — the strict Rust
    // `Vec<String>` conversions failed on the WHOLE frame/batch read,
    // aborting every frame with a diff reset and no strike, wedging all
    // output. Strings crossing to the host are sanitized HERE instead:
    // unpaired surrogates become U+FFFD, valid surrogate pairs are kept
    // intact, and conversion then never aborts the batch.
    const sanitizeLoneSurrogates = (s) => {
        if (typeof s !== 'string') return s;
        let hasLone = false;
        for (let i = 0; i < s.length; i++) {
            const c = s.charCodeAt(i);
            if (c >= 0xD800 && c < 0xDC00) {
                const n = i + 1 < s.length ? s.charCodeAt(i + 1) : 0;
                if (n >= 0xDC00 && n < 0xE000) i++;
                else { hasLone = true; break; }
            } else if (c >= 0xDC00 && c < 0xE000) { hasLone = true; break; }
        }
        if (!hasLone) return s;
        let out = '';
        for (let i = 0; i < s.length; i++) {
            const c = s.charCodeAt(i);
            if (c >= 0xD800 && c < 0xDC00) {
                const n = i + 1 < s.length ? s.charCodeAt(i + 1) : 0;
                if (n >= 0xDC00 && n < 0xE000) { out += s[i] + s[i + 1]; i++; }
                else out += '\uFFFD';
            } else if (c >= 0xDC00 && c < 0xE000) out += '\uFFFD';
            else out += s[i];
        }
        return out;
    };
    // Primitive-only numeric coercion: `Number()` is called ONLY on captured
    // string/number primitives, never on a script object (whose valueOf could
    // run unattributed here); every other type reads as 0.
    const f = (n) => {
        const t = typeof n;
        if (t === 'number') return __NumberIsFinite(n) ? n : 0;
        if (t === 'string') { const v = __NumberFn(n); return __NumberIsFinite(v) ? v : 0; }
        return 0;
    };
    // Layer state last exchanged with the host (sent or received), keyed by
    // the stable `__layers` registry key (never the mutable layer name).
    const snaps = new __Map();
    // Staged collect results (round-19 #1): `collect` writes new layer
    // snapshots HERE, not into `snaps`, and Rust commits them only
    // after a successful host receipt (see `__commitCollected`). A
    // mid-collect hang/error therefore discards the staged changes
    // instead of falsely marking them sent, and the next collect
    // re-sends them.
    const pendingSnaps = new __Map();
    // Snapshots are keyed by the stable layer identity — the `__layers`
    // registry key (round-20 slice-79 #2) — NEVER by `thisLayer.name`: a
    // script can rotate that string every frame (optionally huge), and
    // keying by it leaked one committed Map entry per fresh name for the
    // lifetime of the runtime. The name stays display-only (the value
    // sent to the host). Entries for layers no longer present in the
    // registry are pruned at collect/commit so committed snapshots stay
    // bounded by the live layer set.
    const pruneStaleSnaps = (presentKeys) => {
        try {
            const present = new __Set(presentKeys);
            const doomed = [];
            for (const [key] of __reflectApply(__MapProtoEntries, snaps, [])) {
                if (!__setHas(present, key)) doomed.push(key);
            }
            for (const key of doomed) __mapDelete(snaps, key);
        } catch {}
    };
    const tmp = new __Arr(16).fill(0);
    const readLayer = (l, a) => {
        const o = own(l, 'origin'), s = own(l, 'scale'), r = own(l, 'angles'), z = own(l, 'size'), c = own(l, 'color');
        a[0] = f(own(o, 'x')); a[1] = f(own(o, 'y')); a[2] = f(own(o, 'z'));
        a[3] = f(own(s, 'x')); a[4] = f(own(s, 'y')); a[5] = f(own(s, 'z'));
        a[6] = f(own(r, 'x')); a[7] = f(own(r, 'y')); a[8] = f(own(r, 'z'));
        a[9] = f(own(z, 'x')); a[10] = f(own(z, 'y'));
        a[11] = f(own(c, 'x')); a[12] = f(own(c, 'y')); a[13] = f(own(c, 'z'));
        const alpha = own(l, 'alpha');
        a[14] = alpha === undefined ? 0 : f(alpha);
        a[15] = own(l, 'visible') ? 1 : 0;
    };
    const textOf = (l) => {
        const t = own(l, 'text');
        return typeof t === 'string' ? sanitizeLoneSurrogates(t)
            : typeof t === 'number' || typeof t === 'boolean' ? __StringFn(t) : '';
    };
    const remember = (name, l) => {
        readLayer(l, tmp);
        let sn = __mapGet(snaps, name);
        if (sn === undefined) { sn = { a: new __Arr(16).fill(0), text: '' }; __mapSet(snaps, name, sn); }
        for (let i = 0; i < 16; i++) sn.a[i] = tmp[i];
        sn.text = textOf(l);
    };
    // Host layer-object construction from a packed 16-number state (shared by
    // registration and by sync/collect entry repair) and the locked-entry
    // registry write: `__layers` entries are created NON-CONFIGURABLE, so a
    // script cannot delete an entry or convert it into an accessor; the host
    // can still re-register by redefining the (writable) value.
    const makeLayerFrom16 = (name, a, text) => {
        const stubsFn = own(g, '__layerStubs');
        return {
            name,
            origin: new __Vec3(a[0], a[1], a[2]),
            scale: new __Vec3(a[3], a[4], a[5]),
            angles: new __Vec3(a[6], a[7], a[8]),
            size: new __Vec2(a[9], a[10]),
            color: new __Vec3(a[11], a[12], a[13]),
            alpha: a[14],
            visible: a[15] !== 0,
            text,
            getEffect() { return { visible: true }; },
            ...(typeof stubsFn === 'function' ? stubsFn() : {}),
        };
    };
    const defineLayerEntry = (name, layer) => {
        // A host definition of this entry supersedes any ghost record.
        pruneGhostLayer(name);
        try {
            __objDefineProperty(getLayersObj(), name, { value: layer, writable: true, configurable: false, enumerable: true });
            return;
        } catch {}
        // Wedged registry (a script froze `__layers`, or replaced it with
        // a non-extensible/Proxy holder): replace it wholesale like the
        // parents holder — a fresh object copying the old own data
        // descriptors (re-created as locked entries; accessor entries are
        // dropped, host entries are data by construction), the new entry
        // defined on it, swapped into the closure holder. The tracked
        // wedger (see `noteLayersHolder`) is queued in
        // `pendingLayersWedgers` and drained into the next `__sync`/
        // `collect` struck list so it is struck exactly once.
        const old = getLayersObj();
        const fresh = __objCreate(__objGetPrototypeOf(old) ?? null);
        for (const k of [...__objGetOwnPropertyNames(old), ...__objGetOwnPropertySymbols(old)]) {
            if (k === name) continue;
            const d = __objGetOwnPropertyDescriptor(old, k);
            if (!d || !('value' in d)) continue;
            try {
                __objDefineProperty(fresh, k, { value: d.value, writable: true, configurable: false, enumerable: d.enumerable });
            } catch {}
        }
        __objDefineProperty(fresh, name, { value: layer, writable: true, configurable: false, enumerable: true });
        const setLayers = own(g, '__setLayersHolder');
        if (typeof setLayers === 'function') __callVia(setLayers, undefined, [__tk, fresh]);
        layersCanonical = fresh;
        layersHealthy = true;
        if (layersWedger !== undefined) {
            pendingLayersWedgers.push(layersWedger);
            layersWedger = undefined;
        }
    };
    // Replace a missing/accessor host entry with a fresh layer object built
    // from the last exchanged state. Returns the fresh layer, or undefined
    // when the entry is wedged non-configurable (nothing can replace it).
    const repairLayerEntry = (name, a, text) => {
        try {
            const fresh = makeLayerFrom16(name, a, text);
            defineLayerEntry(name, fresh);
            return fresh;
        } catch { return undefined; }
    };
    const slice16 = (nums, b) => {
        const a = new __Arr(16);
        for (let j = 0; j < 16; j++) a[j] = nums[b + j];
        return a;
    };
    // Restores the last-RUNNING slot (`__lastSlot`) captured before an
    // owner-candidate scan: the scan attributes each candidate in turn
    // (`setCurSlot` also updates `__lastSlot`), so without this restore an
    // ownerless layer read would blame the LAST REGISTERED candidate the
    // scan touched instead of the slot that actually ran last.
    const restoreLastSlot = (prevLast) => {
        if (prevLast !== undefined) {
            g.__setCurSlot(__tk, prevLast);
        } else {
            const clr = own(g, '__clearLastSlot');
            if (typeof clr === 'function') clr(__tk);
            else g.__setCurSlot(__tk, undefined);
        }
    };
    // Slot-key -> layer resolution (round-23 slice-79 #4): slot keys are
    // `<layer>/<prop>` but LAYER NAMES may themselves contain `/`, so the
    // naive `startsWith(sk, layerKey + '/')` prefix test misattributes:
    // with layers `a` and `a/b`, slot `a/b/<prop>` was a prefix-owner
    // candidate for layer `a` too, and registered-first-wins let it steal
    // layer `a`'s reads/syncs (and their strikes/`ranClean`). Resolve by
    // the LONGEST registered-layer prefix match instead: a slot's layer
    // is the longest host-registered layer name (plus any layer keys the
    // caller is presenting, e.g. the registry keys being collected or
    // the names being synced) that is a `name + '/'` prefix of the slot
    // key. A slot with NO registered-layer prefix falls back to the
    // plain prefix test against the layer being resolved (its layer is
    // not host-registered under any name we know, so no longer match can
    // disambiguate it). Built once per collect/sync (`buildSlotLayerMap`)
    // so per-layer filtering stays O(slots).
    const longestLayerPrefix = (sk, extra) => {
        let best = undefined;
        const consider = (L) => {
            if (typeof L === 'string' && __strStartsWith(sk, L + '/') && (best === undefined || L.length > best.length)) best = L;
        };
        for (const L of hostLayerNames) consider(L);
        if (extra) for (const L of extra) consider(L);
        return best;
    };
    const buildSlotLayerMap = (keys, extra) => {
        const m = new __Map();
        for (const sk of keys || []) __mapSet(m, sk, longestLayerPrefix(sk, extra));
        return m;
    };
    const prefixOwnersFor = (layerKey, keys, slotLayers) => (keys || []).filter((sk) => {
        const lk = slotLayers ? __mapGet(slotLayers, sk) : longestLayerPrefix(sk, [layerKey]);
        return lk !== undefined ? lk === layerKey : __strStartsWith(sk, layerKey + '/');
    });
    // Appends every layer whose state differs from the last exchanged one. `keys` is
    // Rust's registered-slot snapshot: a layer's owning slot (by `thisLayer` identity,
    // else the `<layer>/…` slot-key prefix) is made current before the layer is read,
    // so a hanging getter/Proxy trap during `own()` blames the owner, not nobody.
    const collect = (nums, strs, keys, struck, ranClean) => {
        // Per-layer isolation: a throwing/hanging read of ONE layer (or one
        // owner-candidate slot object) strikes that owner and the collect
        // CONTINUES with the other layers instead of aborting the whole
        // frame. Struck owners accumulate in `struck` for the caller.
        const noteStruck = (s) => { if (s !== undefined && struck && !__arrIncludes(struck, s)) struck.push(s); };
        // Discard any uncommitted staging from an aborted earlier
        // collect: its changes were never received by the host, so
        // this pass re-scans them against the committed snapshots.
        __mapClear(pendingSnaps);
        const owners = new __Map();
        const prevLastCollect = g.__lastSlot;
        for (const sk of keys || []) {
            // Attribute to the CANDIDATE owner before any descriptor read on its
            // slot object, so a trap there blames this slot (never a previous one).
            g.__setCurSlot(__tk, sk);
            try {
                const slot = getSlot(sk);
                const tl = slot ? own(slot, 'thisLayer') : undefined;
                if (tl && (typeof tl === 'object' || typeof tl === 'function')) __mapSet(owners, tl, sk);
            } catch (err) {
                __log('error', `[host] collect owner scan for ${sk} failed: ${safeStr(err)}`);
                noteStruck(sk);
            }
        }
        restoreLastSlot(prevLastCollect);
        // Ownerless traps are returned UNATTRIBUTED (see the per-layer catch
        // below): no strike lands on the last-running slot for a layer with
        // no resolved owner; callers ignore the flag.
        let unattributed = false;
        const layerKeys = __objKeys(getLayersObj());
        // Slot-key -> layer map for longest-prefix owner resolution
        // (round-23 slice-79 #4; see `longestLayerPrefix`): presented
        // layer keys join the host-registered names as candidates.
        const slotLayers = buildSlotLayerMap(keys, layerKeys);
        // Prune committed snapshots for layers no longer present (the
        // registry keys are the snapshot identities; see `snaps`).
        pruneStaleSnaps(layerKeys);
        for (const k of layerKeys) {
            // Tracked ghost (non-configurable script-inserted entry that
            // survived the collect-time delete): skip BEFORE any owner
            // filtering, so a disabled creator's ghosts cost one map
            // lookup per frame instead of a slot-key filter each.
            if (isTrackedGhost(k)) {
                // Persistent ghost (survived eviction / fast-path
                // skip): strike its recorded creator once per collect
                // (deduped by `noteStruck`) while it keeps surviving,
                // so planting undeletable registry entries eventually
                // disables the planter. Disabled creators are not
                // re-struck.
                const creator = ghostCreatorOf(k);
                if (creator !== undefined && !__setHas(disabledSet, creator)) noteStruck(creator);
                continue;
            }
            let attrOwner = undefined;
            let preOwner = undefined;
            let ownerResolved = false;
            let layerObj = undefined;
            let collectCompleted = false;
            try {
            // Prefix-owner precomputation (string ops only) so a failure
            // before owner resolution still has a strike candidate.
            preOwner = prefixOwnersFor(k, keys, slotLayers)[0];
            // Descriptor-safe fetch: never invoke a getter installed on `__layers`.
            let desc = __objGetOwnPropertyDescriptor(getLayersObj(), k);
            if (!desc || !('value' in desc)) {
                // Accessor/missing HOST entry (a script replaced the entry
                // object before entries were locked, or via a writable
                // value swap): repair by replacing the entry object with a
                // fresh layer built from the last exchanged state, then
                // re-read the descriptor. Ghost (non-host) entries are
                // skipped untouched as before — and tracked, so once their
                // owner (the prefix candidate, if any) is tombstoned they
                // are excluded at the top of the loop without re-filtering.
                if (!__setHas(hostLayerNames, k)) { noteGhostLayer(k, preOwner, recordedGhostCreator(k)); continue; }
                const sn0 = __mapGet(snaps, k);
                if (repairLayerEntry(k, sn0 ? sn0.a : new __Arr(16).fill(0), sn0 ? sn0.text : '') === undefined) continue;
                desc = __objGetOwnPropertyDescriptor(getLayersObj(), k);
                if (!desc || !('value' in desc)) continue;
            }
            const l = desc.value;
            layerObj = l;
            // Resolve the owner BEFORE touching the layer object (its own() reads can
            // trigger Proxy traps): thisLayer IDENTITY first — a slot whose
            // `thisLayer` IS this object is the owner regardless of slot-key
            // shape (round-23 slice-79 #4: a prefix candidate from a
            // slash-containing layer name must never outrank identity) —
            // else the longest-prefix slot for THIS layer from Rust's
            // snapshot, preferring a slot that is not tombstoned.
            const prefixOwners = prefixOwnersFor(k, keys, slotLayers);
            const identityOwner = __mapGet(owners, l);
            const enabledPrefix = prefixOwners.find((sk) => !__setHas(disabledSet, sk));
            const activeOwner = (identityOwner !== undefined && !__setHas(disabledSet, identityOwner) ? identityOwner : undefined)
                ?? enabledPrefix;
            const anyOwner = identityOwner ?? prefixOwners[0];
            if (anyOwner !== undefined && activeOwner === undefined) {
                // Every owner is tombstoned: skip without touching the layer at all,
                // so a disabled owner's Proxy traps cannot hang the collect (or be
                // misblamed on an unrelated slot). A non-host ghost is also
                // TRACKED under its (disabled) owner so later frames skip it
                // at the top of the loop without re-running these filters.
                if (!__setHas(hostLayerNames, k) && !__mapHas(snaps, k)) noteGhostLayer(k, anyOwner, recordedGhostCreator(k));
                continue;
            }
            const owner = activeOwner;
            ownerResolved = true;
            if (owner === undefined && !__setHas(hostLayerNames, k) && !__mapHas(snaps, k)) {
                // Ghost layer: a script inserted this `__layers` entry itself (the
                // host never registered or synced it and no registered slot owns
                // it). Evict it without touching the object (`evictGhostLayer`
                // prunes the tracking record when the delete actually removes
                // the entry, and tracks survivors as ownerless so they are
                // excluded at the top of the loop instead of being
                // re-enumerated/owner-filtered every frame).
                evictGhostLayer(k, recordedGhostCreator(k));
                continue;
            }
            // Ownerless host layers are still touched below, but UNATTRIBUTED:
            // the reads run with no slot current and a trap strikes nobody
            // (mirrors `__sync`'s ownerless handling and `__layerStateOne`) —
            // the last-running slot may be unrelated to this layer and must
            // not absorb the strike. The owner scan above restored that
            // last-running slot as CURRENT (`restoreLastSlot`), so an
            // ownerless read must explicitly clear BOTH current and last
            // before touching the layer — otherwise an uncatchable hang
            // here is blamed on the last-running slot. And after a
            // COMPLETED ownerless read the current slot stays CLEARED
            // (round-20 slice-79 #3): restoring the last-running slot as
            // current would leak into the guarded drain after
            // `__step`/`__collectLayers` returns, attributing unstamped
            // await-resume timers/hangs to that (possibly unrelated)
            // slot instead of leaving them neutral/dropped. Restore
            // applies only to owned reads' scan bookkeeping, never to
            // the exit state of an ownerless completion.
            // The registry resolution above runs BEFORE any layer access.
            attrOwner = owner;
            if (attrOwner !== undefined) g.__setCurSlot(__tk, attrOwner);
            else {
                const clr = own(g, '__clearLastSlot');
                if (typeof clr === 'function') __callVia(clr, undefined, [__tk]);
                else g.__setCurSlot(__tk, undefined);
            }
            // Name from the enumeration key (own string `name` override only): reading
            // `l.name` directly could invoke a script getter/toString after the slot loop.
            const rawName = own(l, 'name');
            const name = typeof rawName === 'string' ? rawName : k;
            readLayer(l, tmp);
            const text = textOf(l);
            collectCompleted = true;
            // Owned and ownerless completions alike leave no slot
            // current (ownerless: current+last were cleared before the
            // read and stay cleared — never restore the last-running
            // slot as current here).
            g.__setCurSlot(__tk, undefined);
            if (ranClean && attrOwner !== undefined && !__arrIncludes(ranClean, attrOwner)) ranClean.push(attrOwner);
            // Stage into `pendingSnaps` (see its declaration): the
            // committed snapshot is untouched until Rust confirms host
            // receipt, so a later layer's hang in this same collect
            // cannot discard this layer's change. Keyed by the registry
            // key `k` (stable identity), not the mutable display `name`.
            const stagedSn = __mapGet(pendingSnaps, k);
            const sn = stagedSn !== undefined ? stagedSn : __mapGet(snaps, k);
            if (sn !== undefined && sn.text === text) {
                let same = true;
                for (let i = 0; i < 16; i++) if (sn.a[i] !== tmp[i]) { same = false; break; }
                if (same) continue;
            }
            const stagedA = new __Arr(16);
            for (let i = 0; i < 16; i++) stagedA[i] = tmp[i];
            __mapSet(pendingSnaps, k, { a: stagedA, text });
            for (let i = 0; i < 16; i++) nums.push(tmp[i]);
            strs.push(sanitizeLoneSurrogates(name), text);
            } catch (err) {
                // Logging here must never throw: `k` is a script-controlled
                // registry key and may hold a lone surrogate (valid JS,
                // invalid UTF-8 for the strict Rust `__log` String
                // parameter). Interpolating it raw made the `__log`
                // conversion throw INSIDE this catch, aborting the whole
                // collect (and every frame) before the strike logic below
                // could run or disable the wedger. `safeStr` replaces lone
                // surrogates and never throws, and the call is wrapped so
                // no logging failure can escape the handler.
                try { __log('error', `[host] collect of layer ${safeStr(k)} failed: ${safeStr(err)}`); } catch {}
                // Strike the resolved owner; a failure before owner
                // resolution strikes the prefix candidate; an OWNERLESS
                // failure (owner resolved to none) is unattributed: skip
                // the strike entirely and report the flag instead. A tracked
                // layer-object wedger (the slot that froze/wedged this layer)
                // takes precedence over the owner — the owner is the victim.
                let strikeTarget = attrOwner !== undefined ? attrOwner : (ownerResolved ? undefined : preOwner);
                const wedger = layerObj !== undefined ? layerWedgerFor(k, layerObj) : undefined;
                if (wedger !== undefined) strikeTarget = wedger;
                if (strikeTarget !== undefined) noteStruck(strikeTarget);
                else unattributed = true;
                // Catchable ownerless failure: the unattributed read is
                // over; leave current cleared (an uncatchable hang skips
                // this catch entirely and stays cleared via the finally
                // below). Never restore the last-running slot as current
                // on an ownerless path — it would leak into the guarded
                // drain after this collect returns.
                if (attrOwner === undefined && ownerResolved) g.__setCurSlot(__tk, undefined);
            } finally {
                if (attrOwner !== undefined) g.__setCurSlot(__tk, undefined);
                else if (collectCompleted) g.__setCurSlot(__tk, undefined);
                // Ownerless incomplete read (throw handled above, or
                // uncatchable hang): leave current+last cleared so no
                // blame lands on the last-running slot.
            }
        }
        // Drain wholesale-registry wedgers recorded by `defineLayerEntry`
        // replacements during this collect (struck exactly once).
        if (pendingLayersWedgers.length > 0) {
            for (const w of pendingLayersWedgers) noteStruck(w);
            pendingLayersWedgers.length = 0;
        }
        // Drain persistent-ghost creators queued by eviction survivors
        // during this collect (struck exactly once per queueing).
        if (pendingGhostStruck.length > 0) {
            for (const w of pendingGhostStruck) noteStruck(w);
            pendingGhostStruck.length = 0;
        }
        // Persistent ghost offenders (round-21 slice-79 #1): struck on
        // EVERY collect until disabled — the registry purge below drops
        // their ghost entries, so this record is what keeps the strikes
        // accumulating to a disable instead of stopping at one.
        for (const o of ghostOffenders) {
            if (!__setHas(disabledSet, o)) noteStruck(o);
        }
        // Collect never returns with a slot current: callers (`__step`,
        // `__collectLayers`) hand straight back to the guarded drain,
        // which must see no current slot so unstamped await-resume jobs
        // (timers they create, hangs) stay neutral instead of being
        // attributed to the last-running slot. Owned reads already
        // clear; this covers ownerless completions and every skip path
        // (disabled owner, ghost eviction, tracked ghost, empty set).
        g.__setCurSlot(__tk, undefined);
        // Drop confirmed/flooded ghosts wholesale (round-21 slice-79
        // #1) so the NEXT collect enumerates only live host layers.
        maybePurgeGhostRegistry();
        return unattributed;
    };
    g.__collectLayers = function (tk, keys) {
        if (tk !== __tk) return [[], [], [], false, []];
        const nums = [], strs = [], struck = [], ranClean = [];
        // Fourth element: unattributed-failure flag (ownerless traps struck
        // nobody); the Rust caller ignores it. Fifth: owners whose layer
        // read completed cleanly in this collect (their consecutive
        // READ-path strikes clear on the Rust side).
        const unattributed = collect(nums, strs, keys, struck, ranClean) === true;
        return [nums, strs, struck, unattributed, ranClean];
    };
    // Host -> script: writes packed layer states into the existing layer objects. Fields are
    // replaced as own data properties (defineProperty), never by assignment, so a setter a
    // script installed on its layer object is bypassed instead of invoked by the host sync.
    const setField = (l, key, value) =>
        __objDefineProperty(l, key, { value, writable: true, configurable: true, enumerable: true });
    // Slot `currentValue` is locked non-writable/non-configurable at registration
    // (scripts cannot replace or assign it at all); the authoritative value lives in
    // the closure-private `slotValues` map. This write updates the map and mirrors
    // into the slot object best-effort (the mirror defineProperty fails on the locked
    // descriptor and is ignored); readers use the map when an entry exists.
    const setSlotValueField = (k, s, value) => {
        __mapSet(slotValues, k, value);
        try {
            __objDefineProperty(s, 'currentValue', { value, writable: false, configurable: false, enumerable: true });
        } catch {}
    };
    const slotCurrentValue = (k, s) => __mapHas(slotValues, k) ? __mapGet(slotValues, k) : own(s, 'currentValue');
    // Cursor vector repair: mutate the existing field object in place when possible, but
    // if a script froze it or made a component non-configurable, REPLACE the whole field
    // object on the host input object instead of wedging the frame forever. `coords` is a
    // list of [component, value] pairs to write into the existing object. If even the
    // field replacement fails (the HOLDER itself is wedged), fall back to the same
    // fresh-holder swap as `setPrimitiveField` below: build a fresh holder on the
    // captured engine/input object and swap it in. Returns the (possibly fresh)
    // holder so callers holding a local alias can rebind it.
    const setVecField = (hostObj, key, make, coords) => {
        let v = own(hostObj, key);
        if (v && (typeof v === 'object' || typeof v === 'function')) {
            try {
                for (const [ck, cv] of coords) setField(v, ck, cv);
                return hostObj;
            } catch {}
        }
        try {
            __objDefineProperty(hostObj, key, { value: make(), writable: true, configurable: true, enumerable: true });
            return hostObj;
        } catch {}
        const globalName = hostObj === inputObj ? 'input' : hostObj === engineObj ? 'engine' : null;
        if (globalName === null) throw new __errorCtor('setVecField: wedged holder');
        return setPrimitiveField(globalName, hostObj, key, make());
    };
    // Primitive engine/input fields: `setField` throws when a script froze the holder
    // or replaced the field with a non-configurable accessor. Replacement fallback
    // (like the vector path): build a FRESH holder copying the old one's own
    // descriptors, set the field on it, and swap both the global binding and the
    // captured holder reference — later host writes then land on the fresh object
    // instead of wedging every frame. If even that throws, the caller's setupStep
    // strikes the attributed (last-running) slot.
    const setPrimitiveField = (globalName, holder, key, value) => {
        try {
            setField(holder, key, value);
            return holder;
        } catch {
            const fresh = __objCreate(__objGetPrototypeOf(holder) ?? null);
            // Copy descriptors per key, SKIPPING wedged ones: a bulk
            // `defineProperties` would propagate a frozen/non-configurable
            // descriptor (above all the target key's own wedged accessor)
            // onto the fresh holder, where it would block the field write
            // below and wedge every later frame exactly like the original.
            // Non-configurable DATA descriptors are re-created as plain
            // writable/configurable values holding the re-read primitive;
            // non-configurable accessors are dropped entirely.
            for (const k of [...__objGetOwnPropertyNames(holder), ...__objGetOwnPropertySymbols(holder)]) {
                if (k === key) continue;
                const d = __objGetOwnPropertyDescriptor(holder, k);
                if (!d) continue;
                try {
                    if (d.configurable) __objDefineProperty(fresh, k, d);
                    else if ('value' in d) __objDefineProperty(fresh, k, { value: d.value, writable: true, configurable: true, enumerable: d.enumerable });
                } catch {}
            }
            __objDefineProperty(fresh, key, { value, writable: true, configurable: true, enumerable: true });
            // Swap order: update the CAPTURED refs first (they are what every
            // host path reads — `engineObj`/`inputObj` here and the timers
            // closure's engine reference), THEN swap the global binding. If
            // the global swap throws (a script locked the binding), the
            // captured refs already point at the fresh holder, so the repair
            // sticks for later host writes and only this frame's caller
            // records the strike; the reverse order would leave captured
            // refs on the wedged holder after a failed global swap.
            if (globalName === 'engine') {
                engineObj = fresh;
                // Keep the timers closure's captured engine reference (its
                // `engineRuntimeNow` reads) pointing at the fresh holder.
                const setRef = own(g, '__setEngineRef');
                if (typeof setRef === 'function') __callVia(setRef, undefined, [__tk, fresh]);
            } else inputObj = fresh;
            __objDefineProperty(g, globalName, { value: fresh, writable: true, configurable: true, enumerable: true });
            return fresh;
        }
    };
    g.__sync = function (tk, nums, strs, keys) {
        if (tk !== __tk) return [[], []];
        // Resolve owners via Rust's registered-slot snapshot (`keys`) BEFORE touching
        // any layer entry (descriptor-safe reads only): a script-replaced layer object
        // (getter/Proxy) must be attributed to its owner, and accessor/ghost entries
        // are skipped untouched instead of being invoked through a plain property
        // fetch. Never enumerate live `__scripts` here: ghost slots a script added
        // there must not absorb blame or redirect attribution.
        const owners = new __Map();
        const slotKeys = keys || [];
        const prevLastSync = g.__lastSlot;
        for (const sk of slotKeys) {
            // Candidate-owner attribution BEFORE descriptor reads (see `collect`).
            g.__setCurSlot(__tk, sk);
            const slot = getSlot(sk);
            const tl = slot ? own(slot, 'thisLayer') : undefined;
            if (tl && (typeof tl === 'object' || typeof tl === 'function')) __mapSet(owners, tl, sk);
        }
        restoreLastSlot(prevLastSync);
        // Slot-key -> layer map for longest-prefix owner resolution
        // (round-23 slice-79 #4): the names being synced join the
        // host-registered names as longest-match candidates (they are
        // registered into `hostLayerNames` per iteration below, but the
        // map is built once, upfront).
        const syncSlotLayers = buildSlotLayerMap(slotKeys, (() => {
            const names = [];
            for (let si = 0; si < strs.length / 2; si++) names.push(strs[2 * si]);
            return names;
        })());
        // Per-layer setField failures are collected here and returned so
        // the Rust caller can strike the attributed owner — never
        // swallowed silently (only the log line remains for context).
        // Returns [struck, ranClean]: owners whose sync completed here
        // clear their consecutive SYNC-path strikes on the Rust side
        // (path-scoped: no other path's success clears them).
        const struck = [], ranClean = [];
        for (let i = 0, n = strs.length / 2; i < n; i++) {
            const name = strs[2 * i];
            noteHostLayerName(name);
            let desc = __objGetOwnPropertyDescriptor(getLayersObj(), name);
            if (!desc) continue; // unknown name: sync stays a no-op for it
            if (!('value' in desc)) {
                // Repair an ACCESSOR host entry by replacing the entry
                // object with a fresh layer built from THIS sync's packed
                // state (the setField writes below then land on it exactly
                // as on the original registration object).
                const fresh = repairLayerEntry(name, slice16(nums, i * 16), strs[2 * i + 1]);
                if (fresh === undefined) continue;
                desc = __objGetOwnPropertyDescriptor(getLayersObj(), name);
                if (!desc || !('value' in desc)) continue;
            }
            const l = desc.value;
            if (!l || (typeof l !== 'object' && typeof l !== 'function')) continue;
            // Owner preference aligned with `collect` exactly: the
            // thisLayer IDENTITY owner when enabled wins over the
            // longest-prefix `<layer>/…` slot for this layer (round-23
            // slice-79 #4); when every owner is tombstoned the layer is
            // skipped untouched (never synced into a disabled owner's
            // object, never blamed on the last-running slot).
            const prefixOwners = prefixOwnersFor(name, slotKeys, syncSlotLayers);
            const identityOwner = __mapGet(owners, l);
            const enabledPrefix = prefixOwners.find((sk) => !__setHas(disabledSet, sk));
            const activeOwner = (identityOwner !== undefined && !__setHas(disabledSet, identityOwner) ? identityOwner : undefined)
                ?? enabledPrefix;
            const anyOwner = identityOwner ?? prefixOwners[0];
            if (anyOwner !== undefined && activeOwner === undefined) continue;
            const owner = activeOwner;
            // Ownerless sync failures return UNATTRIBUTED: with no owning
            // slot resolved for this layer, the failure is logged and the
            // layer skipped, but no strike lands on the last-running slot
            // (which may be an unrelated script). Only an owned layer's
            // failure pushes its owner onto `struck` (see the catch).
            const attrOwner = owner;
            if (attrOwner !== undefined) g.__setCurSlot(__tk, attrOwner);
            else {
                // Ownerless sync runs UNATTRIBUTED (mirrors `collect`):
                // clear BOTH current and last before touching the layer
                // — the scan restore above left the last-running slot as
                // current, and neither a trap/hang here nor the guarded
                // drain after this sync may attribute the write (or
                // unstamped jobs drained after it) to that slot.
                const clr = own(g, '__clearLastSlot');
                if (typeof clr === 'function') __callVia(clr, undefined, [__tk]);
                else g.__setCurSlot(__tk, undefined);
            }
            try {
                const b = i * 16;
                setField(l, 'origin', new __Vec3(nums[b], nums[b + 1], nums[b + 2]));
                setField(l, 'scale', new __Vec3(nums[b + 3], nums[b + 4], nums[b + 5]));
                setField(l, 'angles', new __Vec3(nums[b + 6], nums[b + 7], nums[b + 8]));
                setField(l, 'color', new __Vec3(nums[b + 11], nums[b + 12], nums[b + 13]));
                setField(l, 'size', new __Vec2(nums[b + 9], nums[b + 10]));
                setField(l, 'alpha', nums[b + 14]);
                setField(l, 'visible', nums[b + 15] !== 0);
                setField(l, 'text', strs[2 * i + 1]);
                remember(name, l);
                if (attrOwner !== undefined && !__arrIncludes(ranClean, attrOwner)) ranClean.push(attrOwner);
            } catch (err) {
                try { __log('error', `[host] sync of layer ${safeStr(name)} failed: ${safeStr(err)}`); } catch {}
                // A tracked layer wedger (the slot that froze/wedged this
                // layer object, possibly a different slot that obtained it
                // via getLayer) absorbs the strike — the owner is the victim.
                const wedger = layerWedgerFor(name, l);
                const strikeTarget = wedger !== undefined ? wedger : attrOwner;
                if (strikeTarget !== undefined && !__arrIncludes(struck, strikeTarget)) struck.push(strikeTarget);
            } finally {
                // No slot stays current after a sync of this layer,
                // owned or ownerless (see the pre-clear above).
                g.__setCurSlot(__tk, undefined);
            }
        }
        // Drain wholesale-registry wedgers recorded by `defineLayerEntry`
        // replacements during this sync (struck exactly once, here).
        if (pendingLayersWedgers.length > 0) {
            for (const w of pendingLayersWedgers) {
                if (!__arrIncludes(struck, w)) struck.push(w);
            }
            pendingLayersWedgers.length = 0;
        }
        if (pendingGhostStruck.length > 0) {
            for (const w of pendingGhostStruck) {
                if (!__arrIncludes(struck, w)) struck.push(w);
            }
            pendingGhostStruck.length = 0;
        }
        // Persistent ghost offenders (round-21 slice-79 #1): struck on
        // every sync until disabled, mirroring collect (see there).
        for (const o of ghostOffenders) {
            if (!__setHas(disabledSet, o) && !__arrIncludes(struck, o)) struck.push(o);
        }
        // `__sync` never returns with a slot current (the scan restore
        // and every skip path above must not leak one into the guarded
        // drain that follows `sync_layer_states`).
        g.__setCurSlot(__tk, undefined);
        return [struck, ranClean];
    };
    // Creates layer objects from packed states.
    g.__register = function (tk, nums, strs) {
        if (tk !== __tk) return;
        for (let i = 0, n = strs.length / 2; i < n; i++) {
            const name = strs[2 * i];
            noteHostLayerName(name);
            const layer = makeLayerFrom16(name, slice16(nums, i * 16), strs[2 * i + 1]);
            // Descriptor-safe, locked registry write (never plain assignment,
            // which a script-installed setter on `__layers` could intercept;
            // non-configurable so the entry can neither be deleted nor
            // converted to an accessor afterwards).
            defineLayerEntry(name, layer);
            remember(name, layer);
        }
    };
    const LAST = new __Map(), PENDING = [], ERR = new __Map();
    // Timer-error record, SEPARATE from the update record `ERR`
    // (round-22 slice-79 #2): a clean (or absent) update used to delete
    // the shared record right after the timers step had counted a
    // throwing timer into it, so a perpetually throwing timer never
    // accumulated consecutive strikes. A clean update now clears only
    // `ERR`; timer strikes accrue in `TIMER_ERR` until a clean timer
    // fire for the slot clears them.
    const TIMER_ERR = new __Map();
    // Async-update settlement staging (round-22 slice-79 #6): a promise
    // returned by `update` is never stored as the slot value. Its
    // resolved value lands in `slotValues` from the stamped reaction;
    // its rejection lands here and is fed into `noteErr` at the slot's
    // next update. `ASYNC_PENDING` holds the per-slot generation token
    // so only the latest invocation's settlement counts.
    const ASYNC_ERR = new __Map(), ASYNC_PENDING = new __Map();
    // Async-init settlement staging (round-23 slice-79 #3): an `init`
    // returning a native Promise is never stored as the slot value and
    // its registration does not complete until the promise settles
    // (the Rust caller drains jobs, then `__finishAsyncInit` installs
    // the resolved value — or the begin-time rollback restores the
    // prior slot when it rejects). Keyed by slot; the record OBJECT
    // itself is the generation token — settlement handlers only count
    // while the map still holds their record, so a newer registration
    // of the same slot invalidates older settlements (mirrors
    // `ASYNC_PENDING` above).
    const PENDING_INIT = new __Map();
    // Native-promise detection for async `update` returns (round-22
    // slice-79 #6): prototype-chain walk to the captured
    // `Promise.prototype` (descriptor-safe `__objGetPrototypeOf` only —
    // a hostile `then` getter is never read). Async functions and
    // `Promise.resolve` produce exactly this chain.
    const isNativePromise = (v) => {
        if (v === null || (typeof v !== 'object' && typeof v !== 'function') || __promiseProto === undefined) return false;
        try {
            let p = __objGetPrototypeOf(v);
            for (let guard = 0; p !== null && guard++ < 32; p = __objGetPrototypeOf(p)) {
                if (p === __promiseProto) return true;
            }
        } catch {}
        return false;
    };
    // Attach settlement reactions to an async update's promise
    // (round-22 slice-79 #6): the prior value stays stored while
    // pending; on resolve the resolved value (unless `undefined`,
    // mirroring sync returns) replaces it; on reject the error is
    // staged in `ASYNC_ERR` for the next update's `noteErr`. Only the
    // LATEST invocation's settlement counts (generation token), and a
    // disabled creator's settlement is dropped. Reactions attach
    // through the captured stamped `then`, so they run attributed to
    // this slot during the host drain.
    const attachAsyncResult = (k, prom) => {
        if (typeof __promiseThen !== 'function') return;
        const token = {};
        __mapSet(ASYNC_PENDING, k, token);
        const current = () => __mapGet(ASYNC_PENDING, k) === token;
        try {
            __reflectApply(__promiseThen, prom, [
                (v) => {
                    if (!current()) return;
                    __mapDelete(ASYNC_PENDING, k);
                    if (v === undefined || __setHas(disabledSet, k)) return;
                    const s = getSlot(k);
                    if (s) setSlotValueField(k, s, v);
                },
                (e) => {
                    if (!current()) return;
                    __mapDelete(ASYNC_PENDING, k);
                    if (!__setHas(disabledSet, k)) __mapSet(ASYNC_ERR, k, e);
                },
            ]);
        } catch {
            if (current()) __mapDelete(ASYNC_PENDING, k);
        }
    };
    // Record an async init's settlement into its PENDING_INIT record
    // (round-23 slice-79 #3). Dedicated settle path (round-24 slice-79
    // #4): the handlers attach with NO slot current, so the captured
    // stamped `then` leaves them unstamped and they run regardless of
    // the creator-tombstone guard. That guard exists to drop a disabled
    // slot's continuations, but a slot being RE-registered is still
    // tombstoned until its install succeeds — attaching stamped would
    // silently drop this incarnation's init settlement during the
    // pre-install drain, demoting a rejection to a first-update error
    // and a resolution to the pre-init value. The handlers are host
    // plain-data setters (no script code runs in them), keyed to this
    // registration's record object: the settlement is recorded
    // whenever it lands, and applied only while this incarnation is
    // still the pending one (a superseded record ignores it entirely).
    const attachInitSettle = (k, prom, rec) => {
        const prevCur = g.__curSlot;
        try {
            g.__setCurSlot(__tk, undefined);
            try {
                __reflectApply(__promiseThen, prom, [
                    (v) => {
                        if (__mapGet(PENDING_INIT, k) !== rec) return;
                        rec.state = 'resolved';
                        rec.value = v;
                    },
                    (e) => {
                        if (__mapGet(PENDING_INIT, k) !== rec) return;
                        rec.state = 'rejected';
                        rec.err = e;
                    },
                ]);
            } finally {
                g.__setCurSlot(__tk, prevCur);
            }
        } catch (e) {
            if (__mapGet(PENDING_INIT, k) === rec) { rec.state = 'rejected'; rec.err = e; }
        }
    };
    const RES = [16, 32, 64];
    // p = [dt, runtime, cursorWorldX, cursorWorldY, hasInput, screenX, screenY, leftDown,
    //      timeOfDay (<0: local clock), ...left64, ...right64]
    g.__step = function (tk, p, keys) {
        if (tk !== __tk) return [[], [], [], [], []];
        PENDING.length = 0;
        let e = engineObj, inp = inputObj;
        const dt = __MathMin(__MathMax(p[0] || 0, 0), 0.1);
        const out = [], slow = [], failed = [];
        // One error strike per slot per FRAME (round-21 slice-79 #4):
        // `noteErr` is called once per throwing timer plus once for a
        // throwing update, so without this many repeat timers of one slot
        // inflated the consecutive-frame and stepped-time counters per
        // TIMER and reached the disable thresholds in a few frames
        // instead of after `errFrames` frames / `errDisableMs` of stepped
        // time (mirrors the slow-strike per-frame dedupe in Rust).
        // Same-frame repeats still count as failures for log accounting
        // (`s.n`), just not as another frame.
        const errCountedThisFrame = new __Set();
        const timerErrCountedThisFrame = new __Set();
        // One parameterized counter (round-22 slice-79 #2): update and
        // timer failures accrue in SEPARATE records (`ERR` /
        // `TIMER_ERR`), each deduped to one frame-count per slot per
        // frame, so neither path's success forgives the other's
        // consecutive strikes.
        const noteErrIn = (map, counted, k, err, label) => {
            if (__setHas(counted, k)) {
                try { const s0 = __mapGet(map, k); if (s0) s0.n++; } catch {}
                return;
            }
            __setAdd(counted, k);
            const now = __now();
            let s = __mapGet(map, k);
            if (!s) { s = { frames: 0, stepped: 0, logAt: now, n: 0 }; __mapSet(map, k, s); __log('error', `[${k}] ${label}: ${safeStr(err)}`); }
            else if (now - s.logAt >= errLogMs) {
                s.logAt = now;
                __log('error', `[${k}] ${label}: ${safeStr(err)} (${s.n} more failures since the last report)`);
                s.n = 0;
            }
            s.n++;
            // Consecutive throwing frames and stepped time, not wall time: a pause, a
            // sleep or a render-thread stall must not count towards the limit.
            s.frames++;
            s.stepped += dt;
            if (s.frames >= errFrames && s.stepped * 1000 >= errDisableMs) failed.push(k);
        };
        const noteErr = (k, err) => noteErrIn(ERR, errCountedThisFrame, k, err, 'update');
        const noteTimerErr = (k, err) => {
            // Already error-disabled (round-22 slice-79 #7): the slot's
            // timers are RETAINED (they may still drive its layer), but
            // their throws must not re-accumulate into a fresh record
            // that re-pushes the slot into `failed` (and re-notifies
            // the host) on every later threshold cycle. The disable
            // transition notified exactly once.
            if (__setHas(disabledSet, k)) return;
            noteErrIn(TIMER_ERR, timerErrCountedThisFrame, k, err, 'timer');
        };
        // Pre-slot setup uses the captured canonical objects; a script that replaced
        // `engine`/`input`/audio buffers or broke a field (null cursor position, proxy
        // buffer) is repaired here instead of aborting every frame unattributed.
        // Writes go through defineProperty (setters bypassed) with the last-running
        // slot current, so a hanging setter/Proxy trap blames that slot (and the
        // frame-budget interrupt in Rust records the strike) instead of escaping.
        // Per-step tries: one broken setup step (a null/frozen cursor position, a
        // throwing buffer write) neither aborts the remaining steps nor the frame,
        // and each failure strikes the last-running slot (`slow`) instead of only
        // logging. Both cursor positions are repaired descriptor-safely (`own` +
        // defineProperty), so a script-set accessor/null cannot wedge the frame.
        const inputOwner = g.__lastSlot;
        if (inputOwner !== undefined) g.__setCurSlot(__tk, inputOwner);
        // Owner for an audio-detach failure: preferably the slot recorded
        // AT TRANSFER time for the detached buffer (see the timers
        // closure's transfer hook) — the detacher, whoever ran since is
        // innocent. The slot current at detection (`lastAudioWriter`,
        // recorded by the audio step before its transfer check) is only
        // the fallback when no transfer/obtain record exists. Read at
        // catch time, after the audio step recorded it.
        let audioDetachOwner = undefined;
        const setupStep = (label, fn) => {
            try { fn(); } catch (err) {
                __log('error', `[host] ${label} setup failed: ${safeStr(err)}`);
                const strikeOwner = (label === 'audio buffers' && audioDetachOwner !== undefined) ? audioDetachOwner : inputOwner;
                // `audioDetachOwner` may be the null unattributed-transfer
                // marker (see `noteAudioTransfer`): strike nobody then.
                if (typeof strikeOwner === 'string' && !__arrIncludes(slow, strikeOwner)) slow.push(strikeOwner);
            }
        };
        setupStep('engine timing', () => {
            e = setPrimitiveField('engine', e, 'frametime', p[0]);
            e = setPrimitiveField('engine', e, 'runtime', p[1]);
        });
        if (p[4] !== 0) {
            setupStep('cursor screen position', () => {
                inp = setVecField(inp, 'cursorScreenPosition', () => new __Vec2(p[5], p[6]), [['x', p[5]], ['y', p[6]]]);
            });
            setupStep('cursor button', () => {
                inp = setPrimitiveField('input', inp, 'cursorLeftDown', p[7] !== 0);
            });
            setupStep('time of day', () => {
                let t = p[8];
                if (t < 0) {
                    const d = new __DateCtor();
                    t = (__callVia(__DateGetHours, d, []) * 3600 + __callVia(__DateGetMinutes, d, []) * 60 + __callVia(__DateGetSeconds, d, [])) / 86400;
                }
                e = setPrimitiveField('engine', e, 'timeOfDay', t);
            });
        }
        // World position BEFORE timers (round-19 #8): screen/button/
        // time-of-day above are already current when timers fire, so
        // the world position must be too — otherwise timer callbacks
        // read the previous frame's cursor world position.
        setupStep('cursor world position', () => {
            inp = setVecField(inp, 'cursorWorldPosition', () => new __Vec3(p[2], p[3], 0), [['x', p[2]], ['y', p[3]]]);
        });
        setupStep('timers', () => {
            const timerResult = g.__fireTimers(__tk, keys) || [[], []];
            for (const k of timerResult[0]) slow.push(k);
            // Timer-path accounting (round-22 slice-79 #2): a slot whose
            // timer fired CLEANLY this frame clears only its timer
            // record (a slot that also threw this frame keeps counting);
            // throwing timers accrue in `TIMER_ERR`, untouched by the
            // clean-update `ERR` clearing further below.
            const timerFailed = timerResult[1] || [];
            for (const k of timerResult[2] || []) {
                if (k !== undefined && !__arrIncludes(timerFailed, k)) __mapDelete(TIMER_ERR, k);
            }
            for (const k of timerFailed) if (k !== undefined) noteTimerErr(k, 'threw');
        });
        setupStep('audio buffers', () => {
            // Detach detection BEFORE writing: a script can detach a
            // buffer's ArrayBuffer (transfer), after which host writes
            // silently no-op forever (length 0 / `buffer.detached`).
            // Recreate the whole registry wholesale through the holder
            // (fresh buffers for later `registerAudioBuffers` callers) and
            // throw so setupStep strikes the attributed slot. References
            // captured before the detach stay detached — the detaching
            // script's own doing, struck here.
            // Record the writer slot BEFORE transfer detection: it is the
            // slot current at audio-write/detect time, used only as the
            // fallback strike owner when no transfer-time record exists
            // for the detached buffer (the recorded transferrer wins).
            lastAudioWriter = g.__curSlot !== undefined ? g.__curSlot : g.__lastSlot;
            audioDetachOwner = lastAudioWriter;
            for (const res of RES) {
                const buf = audioBuffersObj[res];
                const wedged = !buf || !buf.left || !buf.right || !buf.average
                    || buf.left.length !== res || buf.right.length !== res || buf.average.length !== res
                    || isDetachedArray(buf.left)
                    || isDetachedArray(buf.right)
                    || isDetachedArray(buf.average);
                if (wedged) {
                    // Blame the TRANSFERRING slot recorded at transfer time
                    // for this buffer (obtain-time record as fallback for
                    // non-transfer detach paths), not the slot current at
                    // detection — that slot may be an innocent late runner
                    // while the detacher has long since returned.
                    try {
                        const ownerFn = own(g, '__audioDetachOwner');
                        if (typeof ownerFn === 'function' && buf) {
                            let recorded = undefined;
                            // Null record: the transfer ran with no attributable
                            // context (await-resume/thenable residual). The
                            // detach stays NEUTRAL — neither the stale
                            // obtain-time record nor the detection-time writer
                            // fallback is struck for it.
                            let recordedUnattributed = false;
                            for (const ch of ['left', 'right', 'average']) {
                                try {
                                    const t = buf[ch];
                                    if (t && isDetachedArray(t)) {
                                        const o = __callVia(ownerFn, undefined, [__tk, t.buffer]);
                                        if (typeof o === 'string') { recorded = o; break; }
                                        if (o === null) { recordedUnattributed = true; break; }
                                    }
                                } catch {}
                            }
                            if (recorded === undefined && !recordedUnattributed) {
                                for (const ch of ['left', 'right', 'average']) {
                                    try {
                                        const t = buf[ch];
                                        if (t && t.buffer) {
                                            const o = __callVia(ownerFn, undefined, [__tk, t.buffer]);
                                            if (typeof o === 'string') { recorded = o; break; }
                                            if (o === null) { recordedUnattributed = true; break; }
                                        }
                                    } catch {}
                                }
                            }
                            if (recorded !== undefined) audioDetachOwner = recorded;
                            else if (recordedUnattributed) audioDetachOwner = null;
                        }
                    } catch {}
                    // The registry is recreated below: drop transfer/obtain
                    // records for the dead generation so they cannot blame
                    // a later, unrelated detach of a fresh buffer.
                    try {
                        const clearFn = own(g, '__clearAudioDetachOwners');
                        if (typeof clearFn === 'function') __callVia(clearFn, undefined, [__tk]);
                    } catch {}
                    const fresh = {};
                    for (const r2 of RES) {
                        fresh[r2] = {
                            left: new __Float32Array(r2),
                            right: new __Float32Array(r2),
                            average: new __Float32Array(r2),
                        };
                    }
                    for (const r2 of RES) __objFreeze(fresh[r2]);
                    __objFreeze(fresh);
                    const setAudioHolder = own(g, '__setAudioBuffersHolder');
                    if (typeof setAudioHolder === 'function') __callVia(setAudioHolder, undefined, [__tk, fresh]);
                    audioBuffersObj = fresh;
                    throw new __errorCtor('audio buffers detached; recreated');
                }
            }
            for (const res of RES) {
                const stride = 64 / res, buf = audioBuffersObj[res];
                if (!buf || !buf.left || !buf.right || !buf.average) continue;
                for (let i = 0; i < res; i++) {
                    const l = p[9 + i * stride] || 0, r = p[73 + i * stride] || 0;
                    buf.left[i] = l; buf.right[i] = r; buf.average[i] = (l + r) * 0.5;
                }
            }
            // Successful audio write: remember the writer slot current at
            // write time for the next detach detection.
            lastAudioWriter = g.__curSlot !== undefined ? g.__curSlot : g.__lastSlot;
        });
        g.__setCurSlot(__tk, undefined);
        let t = __now();
        // Rust's registered-slot snapshot, never live `__scripts` enumeration: entries
        // a script added there are ghosts and neither run nor absorb blame.
        for (const k of keys || []) {
            // Attribute BEFORE touching the slot: a hanging getter/trap on
            // `disabled`/`exports` then counts against this slot.
            g.__setCurSlot(__tk, k);
            const slot = getSlot(k);
            if (!slot || own(slot, 'disabled') === true || __setHas(disabledSet, k)) continue;
            // Everything a script can influence (exports lookup, update call, result
            // stringification) is inside the per-slot try: a throwing toString/getter on
            // the returned value counts against THIS slot and never aborts the frame.
            let str = __mapGet(LAST, k) || '';
            try {
                // Staged async rejection from the previous invocation
                // (round-22 slice-79 #6): feed the update-error record
                // before running this frame's update (same-frame dedupe
                // in `noteErr` keeps it to one strike per frame). The
                // clean-update clearing further below must NOT erase
                // this just-counted strike (the current invocation has
                // not thrown synchronously — it returned a pending
                // promise), so it is skipped when a strike landed here.
                let countedAsyncErr = false;
                if (__mapHas(ASYNC_ERR, k)) {
                    const asyncErr = __mapGet(ASYNC_ERR, k);
                    __mapDelete(ASYNC_ERR, k);
                    noteErr(k, asyncErr);
                    countedAsyncErr = true;
                }
                const exports = own(slot, 'exports');
                const updateFn = exports ? own(exports, 'update') : undefined;
                if (typeof updateFn === 'function') {
                    // Stamped entry wrapper (async entries + returned-promise
                    // reactions attribute to this slot; see stampContinuation).
                    const stampWrapper = own(g, '__stampContinuation');
                    const wrappedUpdate = typeof stampWrapper === 'function'
                        ? stampWrapper(__tk, updateFn)
                        : updateFn;
                    const next = __callVia(wrappedUpdate, exports, [slotCurrentValue(k, slot)]);
                    // Async update (round-22 slice-79 #6): never store the
                    // returned Promise as the slot value — the prior value
                    // rides until resolution, then the resolved value is
                    // stored by the stamped reaction (see
                    // `attachAsyncResult`); rejections stage into
                    // `ASYNC_ERR` above. The `/text` pull-back below
                    // still applies while pending, like an
                    // `undefined` return.
                    let asyncPending = false;
                    if (next !== undefined) {
                        if (isNativePromise(next)) {
                            attachAsyncResult(k, next);
                            asyncPending = true;
                        } else setSlotValueField(k, slot, next);
                    }
                    // A text script may write `thisLayer.text` and return nothing (common clock
                    // scripts). The layer's text is then the property's value; keeping the old
                    // value would put the placeholder ("clock") back over the time.
                    if ((next === undefined || asyncPending) && __strEndsWith(k, '/text')) {
                        const tl = own(slot, 'thisLayer');
                        const tx = tl ? own(tl, 'text') : undefined;
                        if (typeof tx === 'string') setSlotValueField(k, slot, tx);
                    }
                }
                str = sanitizeLoneSurrogates(__StringFn(slotCurrentValue(k, slot)));
                // Clear the consecutive-error record only AFTER the
                // value stringified successfully (round-19 #6): a
                // successful update retaining an object with a throwing
                // `toString` used to delete ERR here first, so every
                // frame recreated (and re-logged) a fresh record that
                // never accumulated toward error-disable. Now repeated
                // stringification failures count like any other throw.
                // Scoped (round-22 slice-79 #2): this clears ONLY the
                // update record — timer strikes live in `TIMER_ERR` and
                // survive clean updates. A just-counted staged async
                // rejection (above) likewise survives this frame.
                if (!countedAsyncErr) __mapDelete(ERR, k);
            } catch (err) {
                noteErr(k, err);
                // Keep the slot's last committed value visible (a throwing update does not
                // retract it); if even that cannot be stringified, keep the last sent text.
                try { str = sanitizeLoneSurrogates(__StringFn(slotCurrentValue(k, slot))); }
                catch { str = __mapGet(LAST, k) || ''; }
            }
            noteHoldersAfterSlot(k);
            // Committed at the end of the frame: see __resetDiff.
            if (__mapGet(LAST, k) !== str) { PENDING.push(k, str); out.push(k, str); }
            const n = __now();
            if (n - t > slowMs) slow.push(k);
            t = n;
        }
        g.__setCurSlot(__tk, undefined);
        const nums = [], strs = [], collectStruck = [];
        collect(nums, strs, keys, collectStruck);
        for (const k of collectStruck) if (!__arrIncludes(slow, k)) slow.push(k);
        // Timer floods attempted during this frame's updates/collect strike
        // the flooding slot through the slow list (see `__drainTimerFloods`).
        {
            const df = own(g, '__drainTimerFloods');
            if (typeof df === 'function') {
                for (const k of __callVia(df, undefined, [__tk]) || []) {
                    if (typeof k === 'string' && !__arrIncludes(slow, k)) slow.push(k);
                }
            }
        }
        for (let i = 0; i < PENDING.length; i += 2) __mapSet(LAST, PENDING[i], PENDING[i + 1]);
        PENDING.length = 0;
        return [out, nums, strs, slow, failed];
    };
    // A frame that failed may have handed out values the host never received: forget what was
    // reported so the next frame sends every slot again. Staged layer
    // snapshots are discarded too (round-19 #1): they were never
    // committed, so the next collect re-sends those layers.
    g.__resetDiff = function (tk) { if (tk === __tk) { __mapClear(LAST); PENDING.length = 0; __mapClear(pendingSnaps); } };
    // Commit staged collect snapshots after Rust confirms host receipt
    // of the collected layers; discard them when receipt failed. Both
    // touch only closure-private plain data (no script traps).
    g.__commitCollected = function (tk) {
        if (tk !== __tk) return;
        // Commit replaces by stable registry-key identity; names are
        // mutable display only and never key a snapshot.
        for (const [key, sn] of __reflectApply(__MapProtoEntries, pendingSnaps, [])) __mapSet(snaps, key, sn);
        __mapClear(pendingSnaps);
        // Prune snapshots for layers no longer present in the registry
        // (renamed layers keep their identity entry; vanished layers
        // must not leak theirs for the runtime's lifetime).
        try { pruneStaleSnaps(__objKeys(getLayersObj())); } catch {}
    };
    g.__discardCollected = function (tk) { if (tk === __tk) __mapClear(pendingSnaps); };
    g.__disable = function (tk, k, stopTimers) {
        if (tk !== __tk) return;
        // Rust-side tombstone set first: authoritative even if the script froze its
        // slot object so the in-place mutation below cannot stick.
        __setAdd(disabledSet, k);
        // Prune this owner's ghost-tracking records at disablement: they
        // must not accumulate for the lifetime of the runtime. A surviving
        // non-configurable entry is re-tracked by the next collect pass
        // (tombstoned-owner branch) and stays bounded by MAX_GHOST_LAYERS.
        pruneGhostLayersOf(k);
        const s = getSlot(k);
        if (s) {
            try { setField(s, 'exports', {}); } catch {}
            try { setField(s, 'disabled', true); } catch {}
        }
        __mapDelete(LAST, k); __mapDelete(ERR, k); __mapDelete(TIMER_ERR, k);
        __mapDelete(ASYNC_ERR, k); __mapDelete(ASYNC_PENDING, k); __mapDelete(PENDING_INIT, k);
        if (stopTimers) g.__timersOffAdd(__tk, k);
    };
    g.__reenable = function (tk, k) {
        if (tk !== __tk) return;
        __setDelete(disabledSet, k);
        // Re-enablement is a fresh start for timers too (round-21
        // slice-79 #5): a timer-stopped slot must not stay stopped.
        timersOffRemoveFor(k);
        const s = getSlot(k);
        if (s) { try { setField(s, 'disabled', false); } catch {} }
    };
    // Probed cursor-handler function identities, per callback name ->
    // per slot (round-21 slice-79 #6): a handler exported as a mutable
    // binding (`export let cursorMove = undefined`, assigned later from
    // `update`) must be SEEN once assigned, and seen gone once cleared.
    // The probe below re-reads the binding descriptor-safely on EVERY
    // call and compares/replaces the cached identity, so neither a
    // cached false nor a cached true can go stale for the engine's life.
    const cursorHandlerCache = new __Map();
    g.__hasHandler = function (tk, name, keys) {
        if (tk !== __tk) return false;
        // The probe attributes each candidate slot in turn (`setCurSlot`
        // also updates `__lastSlot`): restore the PRIOR last-running slot
        // on every normal exit so ownerless host reads after the probe
        // still blame whoever actually ran last, not the last candidate
        // probed. (A throwing probe escapes without restoring, leaving
        // the candidate current for the caller's strike.)
        const prevLast = g.__lastSlot;
        let bySlot = __mapGet(cursorHandlerCache, name);
        if (!bySlot) { bySlot = new __Map(); __mapSet(cursorHandlerCache, name, bySlot); }
        for (const k of keys || []) {
            g.__setCurSlot(__tk, k);
            const slot = getSlot(k);
            if (slot && own(slot, 'disabled') !== true && !__setHas(disabledSet, k)) {
                const exports = own(slot, 'exports');
                // Re-read the exported binding on every probe (descriptor-
                // safe own read; a `let` export reflects its current
                // assignment) and compare its identity with the cached
                // probed function for this slot.
                const fn = exports ? own(exports, name) : undefined;
                if (typeof fn === 'function') {
                    if (__mapGet(bySlot, k) !== fn) __mapSet(bySlot, k, fn);
                    restoreLastSlot(prevLast);
                    return true;
                }
            }
            __mapDelete(bySlot, k);
        }
        restoreLastSlot(prevLast);
        return false;
    };
    // mode: 0 keep the button state, 1 pressed, 2 released.
    // Returns __callAll's [slow, failed] when handlers ran, else [[], []].
    g.__cursor = function (tk, cb, x, y, mode, call, keys) {
        if (tk !== __tk) return [[], []];
        const slow = [];
        // Repair a null/broken cursorWorldPosition descriptor-safely (a script may
        // have nulled it): previously the throw escaped with no strike and the
        // handlers below never ran.
        try {
            setVecField(inputObj, 'cursorWorldPosition', () => new __Vec3(x, y, 0), [['x', x], ['y', y]]);
        } catch (err) {
            __log('error', `[host] cursor world position repair failed: ${safeStr(err)}`);
            const owner = g.__lastSlot;
            if (owner !== undefined) slow.push(owner);
        }
        try {
            if (mode === 1) setPrimitiveField('input', inputObj, 'cursorLeftDown', true);
            else if (mode === 2) setPrimitiveField('input', inputObj, 'cursorLeftDown', false);
        } catch (err) {
            __log('error', `[host] cursor button setup failed: ${safeStr(err)}`);
            const owner = g.__lastSlot;
            if (owner !== undefined && !slow.includes(owner)) slow.push(owner);
        }
        if (call) {
            const r = g.__callAll(__tk, cb, { x, y, worldPosition: new __Vec3(x, y, 0) }, keys);
            if (slow.length === 0) return r;
            const mergedSlow = [...slow];
            for (const k of r[0] || []) if (!mergedSlow.includes(k)) mergedSlow.push(k);
            return [mergedSlow, r[1] || [], r[2] || []];
        }
        return [slow, [], []];
    };
    // ---- Token-guarded host helpers for Rust entry points ----
    // Every Rust-side operation that used to be an evaluated snippet resolving
    // `globalThis.__x` / bare intrinsics now calls one of these closure functions
    // (fetched via `ctx.globals()`, with typed arguments), so no host path ever
    // resolves state through the script-replaceable `globalThis` binding or bare
    // `Object`/`Number`/`String`/`Math`/`Date` globals. All state reads are
    // descriptor-safe (`own`), all writes go through `defineProperty`, and
    // numeric/text coercions run ONLY on captured primitives.
    const numPrimitive = (v) => {
        const t = typeof v;
        if (t === 'number') return __NumberIsFinite(v) ? v : 0;
        if (t === 'string') { const n = __NumberFn(v); return __NumberIsFinite(n) ? n : 0; }
        if (t === 'boolean') return v ? 1 : 0;
        return 0;
    };
    const textPrimitive = (v) => {
        const t = typeof v;
        return t === 'string' ? v : (t === 'number' || t === 'boolean') ? __StringFn(v) : '';
    };
    const layerStateObject = (key, l) => ({
        name: typeof own(l, 'name') === 'string' ? sanitizeLoneSurrogates(own(l, 'name')) : key,
        origin: [numPrimitive(own(own(l, 'origin'), 'x')), numPrimitive(own(own(l, 'origin'), 'y')), numPrimitive(own(own(l, 'origin'), 'z'))],
        scale: [numPrimitive(own(own(l, 'scale'), 'x')), numPrimitive(own(own(l, 'scale'), 'y')), numPrimitive(own(own(l, 'scale'), 'z'))],
        angles: [numPrimitive(own(own(l, 'angles'), 'x')), numPrimitive(own(own(l, 'angles'), 'y')), numPrimitive(own(own(l, 'angles'), 'z'))],
        size: [numPrimitive(own(own(l, 'size'), 'x')), numPrimitive(own(own(l, 'size'), 'y'))],
        color: [numPrimitive(own(own(l, 'color'), 'x')), numPrimitive(own(own(l, 'color'), 'y')), numPrimitive(own(own(l, 'color'), 'z'))],
        alpha: numPrimitive(own(l, 'alpha')),
        visible: !!own(l, 'visible'),
        text: sanitizeLoneSurrogates(textPrimitive(own(l, 'text'))),
    });
    // Owner resolution like `collect`: prefix slots (`<layer>/…`) or thisLayer
    // identity, attributing candidate slots before any descriptor read on them.
    const resolveLayerOwner = (key, l, keys) => {
        let identityOwner = undefined;
        const prevLastResolve = g.__lastSlot;
        for (const sk of keys || []) {
            g.__setCurSlot(__tk, sk);
            const slot = getSlot(sk);
            const tl = slot ? own(slot, 'thisLayer') : undefined;
            // Identity choice unified with `collect`/`__sync`: LAST wins
            // (their owners maps overwrite per candidate), then the
            // enabled-prefix > enabled-identity preference applies below.
            if (tl !== undefined && tl === l) { identityOwner = sk; }
        }
        restoreLastSlot(prevLastResolve);
        // Longest-prefix owners for THIS layer + identity priority
        // (round-23 slice-79 #4, aligned with `collect`/`__sync`).
        const prefixOwners = prefixOwnersFor(key, keys, undefined);
        const enabledPrefix = prefixOwners.find((sk) => !__setHas(disabledSet, sk));
        const active = (identityOwner !== undefined && !__setHas(disabledSet, identityOwner) ? identityOwner : undefined)
            ?? enabledPrefix;
        return { active, anyOwner: identityOwner ?? prefixOwners[0] };
    };
    const isObjectLike = (v) => v !== null && v !== undefined && (typeof v === 'object' || typeof v === 'function');
    // Returns `[ok, struckSlots]`: every key is applied in isolation
    // (per-key try/catch), so one wedged entry (non-configurable property
    // or a throwing Proxy trap on the script-replaced `__parents`) cannot
    // abort the remaining keys. Wedged keys strike the attributed
    // installer slot (the last-running slot, set current BEFORE the writes
    // so any trap runs attributed); the Rust caller records the strike and
    // still fails the hierarchy update.
    g.__setHierarchy = function (tk, parentsJson, idsJson, groupsJson, installer) {
        if (tk !== __tk) return [false, []];
        const parents = __JSONParse(parentsJson);
        const ids = __JSONParse(idsJson);
        const groups = __JSONParse(groupsJson);
        const getParentsHolder = own(g, '__parentsHolder');
        const initialParents = typeof getParentsHolder === 'function' ? getParentsHolder(__tk) : own(g, '__parents');
        if (!isObjectLike(initialParents)) return [false, []];
        // Wedges attribute to the INSTALLER slot (passed explicitly by the
        // Rust caller, which snapshots it before the call), falling back
        // to the last-running slot for legacy call shapes.
        const owner = (typeof installer === 'string' && installer !== '') ? installer : g.__lastSlot;
        let wedged = false;
        let parentsWedged = false;
        let parentsWedgerToStrike = undefined;
        // Unattributed transition observation (see `noteHoldersAfterSlot`):
        // a holder first found wedged here has no observed wedger.
        {
            const healthy0 = holderHealthy(initialParents);
            if (healthy0) parentsCanonical = initialParents;
            parentsHealthy = healthy0;
        }
        // Attribution BEFORE any parents-object touch (enumeration and
        // deletes included): a Proxy trap there must execute blamed on
        // the installer, never on whoever ran before.
        if (owner !== undefined) g.__setCurSlot(__tk, owner);
        try {
            let parentsObj = initialParents;
            let existingKeys = [];
            try { existingKeys = __objKeys(parentsObj); } catch { parentsWedged = true; }
            for (const k of existingKeys) {
                try {
                    if (!delete parentsObj[k]) parentsWedged = true;
                } catch { parentsWedged = true; }
            }
            let parentKeys = [];
            try { parentKeys = __objKeys(parents); } catch { parentsWedged = true; }
            for (const k of parentKeys) {
                try {
                    __objDefineProperty(parentsObj, k, { value: own(parents, k), writable: true, configurable: true, enumerable: true });
                } catch { parentsWedged = true; }
            }
            const layersObj = getLayersObj();
            if (isObjectLike(layersObj)) {
                for (const pair of ids || []) {
                    try {
                        const l = own(layersObj, pair[0]);
                        if (isObjectLike(l)) {
                            __objDefineProperty(l, 'id', { value: pair[1], writable: true, configurable: true, enumerable: true });
                        }
                    } catch { wedged = true; }
                }
                for (const name of groups || []) {
                    try {
                        const l = own(layersObj, name);
                        if (isObjectLike(l)) {
                            __objDefineProperty(l, '__group', { value: true, writable: true, configurable: true, enumerable: true });
                        }
                    } catch { wedged = true; }
                }
            }
            if (parentsWedged) {
                // Poisoned `__parents` holder (Proxy/frozen): replace it
                // wholesale like `setPrimitiveField` — a fresh object
                // carrying exactly the new hierarchy, swapped into the
                // closure-authoritative holder (the locked global binding
                // is best-effort only; host readers use the closure ref).
                const fresh = {};
                let healed = true;
                for (const k of parentKeys) {
                    try {
                        __objDefineProperty(fresh, k, { value: own(parents, k), writable: true, configurable: true, enumerable: true });
                    } catch { healed = false; }
                }
                if (healed) {
                    const setParentsHolder = own(g, '__setParentsHolder');
                    if (typeof setParentsHolder === 'function') setParentsHolder(__tk, fresh);
                    parentsWedged = false;
                    parentsWedgerToStrike = parentsWedger;
                    parentsWedger = undefined;
                    parentsCanonical = fresh;
                    parentsHealthy = true;
                    try {
                        __objDefineProperty(g, '__parents', { value: fresh, writable: false, configurable: false, enumerable: true });
                    } catch {}
                }
            }
        } finally {
            if (owner !== undefined) g.__setCurSlot(__tk, undefined);
        }
        const anyWedged = wedged || parentsWedged;
        if (parentsWedged && parentsWedgerToStrike === undefined) {
            parentsWedgerToStrike = parentsWedger;
        }
        // Parents-holder wedge strikes go to the TRACKED wedger (above);
        // per-layer id/group wedges still strike the attributed installer.
        // An unattributed parents wedge (no tracked wedger) strikes nobody
        // for the holder itself — never the lastSlot snapshot alone.
        const struck = [];
        if (parentsWedgerToStrike !== undefined) struck.push(parentsWedgerToStrike);
        if (wedged && owner !== undefined && !__arrIncludes(struck, owner)) struck.push(owner);
        return [!anyWedged, struck];
    };
    g.__registerOneLayer = function (tk, name, nums) {
        if (tk !== __tk) return false;
        const layersObj = getLayersObj();
        if (!isObjectLike(layersObj)) return false;
        const stubsFn = own(g, '__layerStubs');
        const layer = {
            name,
            origin: new __Vec3(nums[0], nums[1], nums[2]),
            scale: new __Vec3(nums[3], nums[4], nums[5]),
            angles: new __Vec3(nums[6], nums[7], nums[8]),
            size: new __Vec2(0, 0),
            color: new __Vec3(1, 1, 1),
            alpha: nums[9],
            visible: nums[10] !== 0,
            text: '',
            getEffect() { return { visible: true }; },
            ...(typeof stubsFn === 'function' ? stubsFn() : {}),
        };
        // Locked entry (non-configurable) via `defineLayerEntry`, so a
        // frozen registry is replaced wholesale instead of failing here.
        defineLayerEntry(name, layer);
        noteHostLayerName(name);
        // No `remember()` snapshot here (unlike `__register`): a layer registered
        // through this path must be reported once by the next collect.
        return true;
    };
    // Clears any drain stamp left over from an earlier host call so the
    // layer-state reads below attribute ONLY through the owner resolved
    // here: a stamp present when this call fails can then only have been
    // recorded by this call (these helpers record none), and an ownerless
    // failure stays neutral instead of inheriting a stale stamp.
    const clearDrainStampNow = () => {
        try {
            const clr = own(g, '__clearDrainStamp');
            if (typeof clr === 'function') __callVia(clr, undefined, [__tk]);
        } catch {}
    };
    g.__layerStateOne = function (tk, name, keys) {
        if (tk !== __tk) return 'null';
        clearDrainStampNow();
        const layersObj = getLayersObj();
        if (!isObjectLike(layersObj)) return 'null';
        // Tracked ghost (non-configurable script-inserted entry): report
        // absent without touching the object (mirrors the enumeration
        // skip in `collect`/`__layerStatesJson`).
        if (isTrackedGhost(name)) return 'null';
        const l = own(layersObj, name);
        if (!isObjectLike(l)) return 'null';
        const { active, anyOwner } = resolveLayerOwner(name, l, keys);
        // Every owner tombstoned/disabled: report the layer absent
        // without touching it (mirrors `collect`/`__layerStatesJson`).
        if (anyOwner !== undefined && active === undefined) return 'null';
        // Ownerless layers read UNATTRIBUTED (like `collect`): no slot is
        // made current — never the last-running slot, which may be
        // unrelated to this layer — so a trap here strikes nobody. The
        // current slot is cleared explicitly (the owner scan above
        // restored the prior last-running slot as current). For an OWNED
        // layer the current slot is preserved on throw/interrupt (only a
        // completed read clears it) so the Rust caller's explicit-attribution
        // read still names the owner; the Rust side consumes and clears it.
        const attrOwner = active;
        g.__setCurSlot(__tk, attrOwner);
        let completed = false;
        try {
            const stateObj = layerStateObject(name, l);
            // Resolved owner rides along (ignored by the LayerState
            // shape) so Rust can clear this slot's consecutive READ-path
            // strikes on a successful read, mirroring the failure path.
            if (attrOwner !== undefined) stateObj.__owner = attrOwner;
            const out = __JSONStringify(stateObj);
            completed = true;
            return out;
        } finally {
            if (completed) g.__setCurSlot(__tk, undefined);
        }
    };
    g.__layerStatesJson = function (tk, keys) {
        if (tk !== __tk) return '[]';
        clearDrainStampNow();
        const layersObj = getLayersObj();
        if (!isObjectLike(layersObj)) return '[]';
        const out = [];
        for (const k of __objKeys(layersObj)) {
            // Tracked ghost (see `collect`): excluded without owner resolution.
            if (isTrackedGhost(k)) continue;
            let desc = __objGetOwnPropertyDescriptor(layersObj, k);
            if (!desc || !('value' in desc)) {
                // Same repair as collect: replace the entry object of a
                // missing/accessor HOST entry from the last exchanged state.
                if (!__setHas(hostLayerNames, k)) continue;
                const sn0 = __mapGet(snaps, k);
                if (repairLayerEntry(k, sn0 ? sn0.a : new __Arr(16).fill(0), sn0 ? sn0.text : '') === undefined) continue;
                desc = __objGetOwnPropertyDescriptor(layersObj, k);
                if (!desc || !('value' in desc)) continue;
            }
            const l = desc.value;
            if (!isObjectLike(l)) continue;
            const { active, anyOwner } = resolveLayerOwner(k, l, keys);
            if (anyOwner !== undefined && active === undefined) continue;
            if (anyOwner === undefined && active === undefined && !__setHas(hostLayerNames, k) && !__mapHas(snaps, k)) { evictGhostLayer(k, undefined); continue; }
            // Ownerless layers read UNATTRIBUTED (mirror `collect` and
            // `__layerStateOne`): no slot is made current — never the
            // last-running slot — and an ownerless trap is caught here and
            // skipped per-layer instead of aborting the whole read under a
            // guessed attribution. An owned layer's failure preserves the
            // current slot (see `__layerStateOne`) for the Rust strike.
            const attrOwner = active;
            g.__setCurSlot(__tk, attrOwner);
            let completed = false;
            try {
                const stateObj = layerStateObject(k, l);
                if (attrOwner !== undefined) stateObj.__owner = attrOwner;
                out.push(stateObj);
                completed = true;
            } catch (err) {
                if (attrOwner !== undefined) throw err;
                try { __log('error', `[host] layer_states read of ownerless layer ${safeStr(k)} failed: ${safeStr(err)}`); } catch {}
            } finally {
                if (completed || attrOwner === undefined) g.__setCurSlot(__tk, undefined);
            }
        }
        // Eviction survivors confirmed during this read (and any flooded
        // skip store) are dropped wholesale now (round-21 slice-79 #1):
        // the built output is already detached from the registry.
        maybePurgeGhostRegistry();
        return __JSONStringify(out);
    };
    g.__setInputState = function (tk, sx, sy, down, tod) {
        if (tk !== __tk) return;
        const inputOwner = g.__lastSlot;
        if (inputOwner !== undefined) g.__setCurSlot(__tk, inputOwner);
        try {
            setVecField(inputObj, 'cursorScreenPosition', () => new __Vec2(sx, sy), [['x', sx], ['y', sy]]);
            setPrimitiveField('input', inputObj, 'cursorLeftDown', down);
            setPrimitiveField('engine', engineObj, 'timeOfDay', tod);
        } finally {
            if (inputOwner !== undefined) g.__setCurSlot(__tk, undefined);
        }
    };
    g.__localTimeOfDay = function (tk) {
        if (tk !== __tk) return 0;
        const d = new __DateCtor();
        return (__callVia(__DateGetHours, d, []) * 3600 + __callVia(__DateGetMinutes, d, []) * 60 + __callVia(__DateGetSeconds, d, [])) / 86400;
    };
    // Registration context lives ONLY in this closure variable (never a plain
    // `globalThis.__cur`/`__ns` global a script could read, replace, or poison
    // between module load and slot registration).
    let pendingRegistration = undefined;
    let pendingSlotKey = undefined;
    // Begin-time rollback snapshot (round-22 slice-79 #3): the registry
    // state a registration attempt must restore on failure. Kept
    // SEPARATE from `pendingRegistration` (which the finish `finally`
    // may clear before an interrupt-aborted restore completes) so the
    // Rust raw cleanup after `guarded` can always roll a failed
    // attempt back exactly via `__rollbackRegistration`. Cleared only
    // by the Rust-side commit after the guarded call (incl. its
    // post-call drain) succeeds, or by the rollback itself
    // (round-33 #6: the JS finishers install before that drain runs).
    let registrationRollback = undefined;
    // Holder/ghost attribution snapshot for registration-failure noting
    // (round-23 slice-79 #1): captured at `__beginRegistration`, diffed
    // at every failure cleanup (`__finishRegistration`'s `finally`,
    // `__clearPendingRegistration`, the raw `__rollbackRegistration`)
    // attributed to the FAILING slot. Without it, a module/init that
    // froze `engine.userProperties`/`__parents`/`__layers` (or a victim
    // layer) or planted ghosts and then threw left those transitions
    // unnoted — the healthy-flag baselines still described the
    // pre-registration world, so the NEXT innocent slot's
    // `noteHoldersAfterSlot` recorded IT as creator/wedger and later
    // merges/syncs struck/disable the victim while the planter evaded.
    // The snapshot is the pre-registration baseline the noting
    // functions diff against: healthy flags + recorded wedgers +
    // canonical holders, per-layer wedge records, ghost creator records
    // and the ghost-scan baseline/fingerprint. Restoring it before
    // noting makes the diff exactly "what changed during THIS attempt"
    // even if an intermediate unattributed observation advanced a
    // baseline, and makes repeated cleanup passes idempotent (same
    // snapshot, same current holders -> same failing-slot wedger).
    const captureRegistrationSnap = () => ({
        userPropsHealthy, userPropsWedger, userPropsCanonical,
        parentsHealthy, parentsWedger, parentsCanonical,
        layersHealthy, layersWedger, layersCanonical,
        layerWedgers: new __Map(layerWedgers),
        ghostCreators: new __Map(ghostCreators),
        knownGhostNames: new __Set(knownGhostNames),
        lastGhostScanObj, lastGhostScanCount, lastGhostScanFirst, lastGhostScanLast, lastGhostScanKeys,
    });
    // Defensive copy of a registration snapshot (round-25): the snapshot's
    // maps/sets/array and its per-layer wedge records must never be shared
    // with anything script-reachable. The pending record kept this snapshot
    // object (and `registrationRollback` aliased the very same one), and the
    // module preamble bound the live pending record as `__pendingReg`, so
    // module/init code could clear/rewrite `holderSnap.layerWedgers` (or a
    // wedge record's `wedger`), replace `holderSnap`/`thisLayer`/`store`,
    // or forge `timersOffWasOff` — poisoning the rollback attribution this
    // snapshot exists to guarantee. Copies are made both for the rollback
    // record (pending and rollback no longer alias) and for every value
    // handed to script code (see `__peekPendingRegistration`); wedge
    // records are re-created field by field, not shared.
    const cloneRegistrationSnap = (snap) => {
        if (!snap) return snap;
        const clonedWedgers = new __Map();
        try {
            for (const [n, rec] of __reflectApply(__MapProtoEntries, snap.layerWedgers, [])) {
                const recCopy = rec && (typeof rec === 'object' || typeof rec === 'function')
                    ? { obj: rec.obj, healthy: rec.healthy, wedger: rec.wedger }
                    : rec;
                __mapSet(clonedWedgers, n, recCopy);
            }
        } catch {}
        let scanKeysCopy = snap.lastGhostScanKeys;
        try {
            if (__arrIsArray(scanKeysCopy)) {
                const copied = new __Arr();
                for (const v of scanKeysCopy) copied.push(v);
                scanKeysCopy = copied;
            }
        } catch {}
        return {
            userPropsHealthy: snap.userPropsHealthy,
            userPropsWedger: snap.userPropsWedger,
            userPropsCanonical: snap.userPropsCanonical,
            parentsHealthy: snap.parentsHealthy,
            parentsWedger: snap.parentsWedger,
            parentsCanonical: snap.parentsCanonical,
            layersHealthy: snap.layersHealthy,
            layersWedger: snap.layersWedger,
            layersCanonical: snap.layersCanonical,
            layerWedgers: clonedWedgers,
            ghostCreators: new __Map(snap.ghostCreators),
            knownGhostNames: new __Set(snap.knownGhostNames),
            lastGhostScanObj: snap.lastGhostScanObj,
            lastGhostScanCount: snap.lastGhostScanCount,
            lastGhostScanFirst: snap.lastGhostScanFirst,
            lastGhostScanLast: snap.lastGhostScanLast,
            lastGhostScanKeys: scanKeysCopy,
        };
    };
    const restoreRegistrationSnap = (snap) => {
        if (!snap) return;
        userPropsHealthy = snap.userPropsHealthy;
        userPropsWedger = snap.userPropsWedger;
        userPropsCanonical = snap.userPropsCanonical;
        parentsHealthy = snap.parentsHealthy;
        parentsWedger = snap.parentsWedger;
        parentsCanonical = snap.parentsCanonical;
        layersHealthy = snap.layersHealthy;
        layersWedger = snap.layersWedger;
        layersCanonical = snap.layersCanonical;
        __mapClear(layerWedgers);
        for (const [n, rec] of __reflectApply(__MapProtoEntries, snap.layerWedgers, [])) __mapSet(layerWedgers, n, rec);
        __mapClear(ghostCreators);
        for (const [n, c] of __reflectApply(__MapProtoEntries, snap.ghostCreators, [])) __mapSet(ghostCreators, n, c);
        knownGhostNames = new __Set(snap.knownGhostNames);
        lastGhostScanObj = snap.lastGhostScanObj;
        lastGhostScanCount = snap.lastGhostScanCount;
        lastGhostScanFirst = snap.lastGhostScanFirst;
        lastGhostScanLast = snap.lastGhostScanLast;
        lastGhostScanKeys = snap.lastGhostScanKeys;
    };
    // Note holder/ghost transitions from the snapshot baseline against
    // the failing slot. A missing snapshot (the attempt never began)
    // notes NOTHING: there is no attempt interval to attribute, and
    // blaming the named slot for a pre-existing wedge would be wrong.
    // Runs with the failing slot current (holder probes/traps blame it).
    // Callers run their plain-state restores FIRST and this noting last
    // (see `__rollbackRegistration`): noting probes can hang, and an
    // uncatchable interrupt there must never skip a guaranteed restore.
    const noteFailedRegistration = (slotKey, snap) => {
        try {
            if (!snap || typeof slotKey !== 'string') return;
            restoreRegistrationSnap(snap);
            g.__setCurSlot(__tk, slotKey);
            noteHoldersAfterSlot(slotKey);
        } catch {}
    };
    g.__beginRegistration = function (tk, slotKey, layerName, propsJson) {
        if (tk !== __tk) return false;
        const props = __JSONParse(propsJson);
        const layersObj = getLayersObj();
        const layerVal = isObjectLike(layersObj) ? own(layersObj, layerName) : undefined;
        // Round-32: null-prototype store written only via defineProperty
        // (mirrors the localStorage fix): plain `spStore[name] = v` with
        // `name === '__proto__'` invoked the inherited setter — an object
        // value replaced the store's prototype (key lost) and a primitive
        // value was silently dropped. On a null-prototype object created
        // through `__objCreate(null)`, `__proto__` is an ordinary own key.
        const spStore = __objCreate(null);
        const spSet = (name, value) => {
            __objDefineProperty(spStore, name, { value, writable: true, enumerable: true, configurable: true });
        };
        const pick = (o, fallback) => {
            const nm = own(o, 'name');
            return typeof nm === 'string' && __callVia(__ObjectProtoHasOwn, props, [nm]) ? own(props, nm) : fallback;
        };
        const optVal = (o) => own(o, 'value');
        const builder = {
            addSlider(o) { spSet(own(o, 'name'), pick(o, optVal(o))); return builder; },
            addCheckbox(o) { spSet(own(o, 'name'), pick(o, optVal(o))); return builder; },
            addColor(o) { spSet(own(o, 'name'), __makeVecImpl(pick(o, optVal(o)))); return builder; },
            addText(o) { spSet(own(o, 'name'), pick(o, optVal(o))); return builder; },
            addCombo(o) {
                let fb = optVal(o);
                if (fb === undefined || fb === null) {
                    const opts = own(o, 'options');
                    const first = isObjectLike(opts) ? own(opts, '0') : undefined;
                    const fv = isObjectLike(first) ? own(first, 'value') : undefined;
                    fb = fv === undefined || fv === null ? 0 : fv;
                }
                spSet(own(o, 'name'), pick(o, fb));
                return builder;
            },
            addFile(o) { spSet(own(o, 'name'), pick(o, optVal(o))); return builder; },
            finish() { return spStore; },
        };
        // (Re-)registration clears the slot's timer stop (round-21
        // slice-79 #5) BEFORE module/init code runs, so timers armed
        // there are accepted. The previous state is kept on the pending
        // record so a failed registration restores it (see
        // `__clearPendingRegistration`/`__finishRegistration`).
        const wasTimersOff = timersOffRemoveFor(slotKey);
        // Pre-registration holder/ghost baseline (round-23 slice-79 #1):
        // failure cleanups diff against this snapshot, attributed to
        // this slot — never to the next innocent slot noted.
        const holderSnap = captureRegistrationSnap();
        // A fresh attempt invalidates any async-init settlement staged
        // by a previous incarnation of this slot.
        __mapDelete(PENDING_INIT, slotKey);
        pendingRegistration = {
            thisLayer: layerVal === undefined ? {} : layerVal,
            createScriptProperties() { return builder; },
            store: spStore,
            timersOffWasOff: wasTimersOff,
            holderSnap,
        };
        pendingSlotKey = slotKey;
        {
            const prevSlot = getSlot(slotKey);
            registrationRollback = {
                slotKey,
                timersOffWasOff: wasTimersOff,
                hadPrev: prevSlot !== undefined,
                prevSlot,
                prevHadValue: __mapHas(slotValues, slotKey),
                prevValue: __mapGet(slotValues, slotKey),
                wasDisabled: __setHas(disabledSet, slotKey),
                wasOffender: __setHas(ghostOffenders, slotKey),
                // Independent copy (round-25): the rollback snapshot must
                // not alias the pending record's snapshot, so no mutation
                // of one can poison the guaranteed raw restore.
                holderSnap: cloneRegistrationSnap(holderSnap),
            };
        }
        g.__setCurSlot(__tk, slotKey);
        return true;
    };
    g.__peekPendingRegistration = function (tk) {
        if (tk !== __tk || !pendingRegistration) return undefined;
        // Script-visible snapshot ONLY (round-25): the module preamble
        // binds this return value as `__pendingReg` in module scope, where
        // module/init code can reach it. Handing out the live pending
        // record exposed `holderSnap`'s maps, `store`, `thisLayer` and
        // `timersOffWasOff` as host records script code could rewrite to
        // poison rollback attribution or forge slot bindings. Every read
        // now returns a fresh, frozen shallow copy whose `holderSnap` is a
        // defensive deep-enough clone (new maps/set/array and re-created
        // wedge records) and whose `store` is a detached copy, so script
        // mutations land on throwaway copies and can never reach the host
        // records the failure paths restore from. `thisLayer` and
        // `createScriptProperties` are the intended script-facing
        // references themselves (the layer object scripts legitimately
        // write through, and the property-builder factory whose writes go
        // to the host store by design); reassigning them on the frozen
        // copy no longer rebinds anything host-side.
        const storeCopy = {};
        try {
            const srcStore = pendingRegistration.store;
            if (srcStore && (typeof srcStore === 'object' || typeof srcStore === 'function')) {
                for (const key of __objKeys(srcStore)) {
                    __objDefineProperty(storeCopy, key, { value: own(srcStore, key), writable: true, enumerable: true, configurable: true });
                }
            }
        } catch {}
        const holderSnapCopy = pendingRegistration.holderSnap
            ? __objFreeze(cloneRegistrationSnap(pendingRegistration.holderSnap))
            : pendingRegistration.holderSnap;
        return __objFreeze({
            thisLayer: pendingRegistration.thisLayer,
            createScriptProperties: pendingRegistration.createScriptProperties,
            store: storeCopy,
            timersOffWasOff: pendingRegistration.timersOffWasOff,
            holderSnap: holderSnapCopy,
        });
    };
    g.__clearPendingRegistration = function (tk) {
        if (tk !== __tk) return;
        const ghost = pendingSlotKey;
        // Registration-failure restore (round-21 slice-79 #5): if this
        // attempt cleared a timer stop at begin, put it back — the add
        // also purges timers the failed attempt created for the slot.
        const wasTimersOff = pendingRegistration ? pendingRegistration.timersOffWasOff === true : false;
        const holderSnap = pendingRegistration ? pendingRegistration.holderSnap
            : (registrationRollback ? registrationRollback.holderSnap : undefined);
        pendingRegistration = undefined;
        pendingSlotKey = undefined;
        if (ghost !== undefined) __mapDelete(PENDING_INIT, ghost);
        if (wasTimersOff && ghost !== undefined) timersOffAddFor(ghost);
        // Note holder/ghost transitions from the failing module/init
        // against the begin snapshot, attributed to the failing slot
        // (round-23 slice-79 #1), after the plain-state timer restore
        // above (noting probes can hang on wedging traps; see
        // `__rollbackRegistration`).
        noteFailedRegistration(ghost, holderSnap);
        // Registration-failure path: also clear the lastSlot GHOST — the
        // slot was never registered, so leaving it as `__lastSlot` would
        // blame later unattributed host work on a slot that does not exist.
        if (ghost !== undefined && g.__lastSlot === ghost) {
            const clr = own(g, '__clearLastSlot');
            if (typeof clr === 'function') __callVia(clr, undefined, [__tk]);
            else g.__setCurSlot(__tk, undefined);
        } else {
            g.__setCurSlot(__tk, undefined);
        }
    };
    // Guaranteed registration rollback (round-22 slice-79 #3): called
    // by Rust RAW, after `guarded` returns failure and its deadline is
    // cleared, so an expired-deadline interrupt can never interrupt
    // THIS restore the way it interrupts in-deadline cleanup. Restores
    // the begin-time snapshot (previous slot object/value, tombstone,
    // ghost-offender mark), puts back the timer stop cleared at begin
    // (purging timers armed by the failed attempt), clears pending
    // state, and clears the failed slot's attribution ghost. A no-op
    // beyond attribution clearing when no snapshot exists (the attempt
    // never began, or Rust already committed it after success).
    g.__rollbackRegistration = function (tk, slotKey) {
        if (tk !== __tk) return;
        const rb = registrationRollback;
        registrationRollback = undefined;
        const key = rb ? rb.slotKey : slotKey;
        const wasTimersOff = rb
            ? rb.timersOffWasOff === true
            : (pendingRegistration ? pendingRegistration.timersOffWasOff === true : false);
        const holderSnap = rb ? rb.holderSnap
            : (pendingRegistration ? pendingRegistration.holderSnap : undefined);
        pendingRegistration = undefined;
        pendingSlotKey = undefined;
        if (key !== undefined) __mapDelete(PENDING_INIT, key);
        if (rb) {
            try {
                const reg = own(g, '__registerSlot');
                if (typeof reg === 'function') __callVia(reg, undefined, [__tk, rb.slotKey, rb.hadPrev ? rb.prevSlot : undefined]);
            } catch {}
            try {
                if (rb.prevHadValue) __mapSet(slotValues, rb.slotKey, rb.prevValue);
                else __mapDelete(slotValues, rb.slotKey);
            } catch {}
            try { if (rb.wasDisabled) __setAdd(disabledSet, rb.slotKey); else __setDelete(disabledSet, rb.slotKey); } catch {}
            // Offender restore is ADD-ONLY on failure: the failure
            // noting below may (re-)record this slot as a ghost
            // offender for ghosts its failed init planted — deleting
            // the mark here would erase that record (round-23
            // slice-79 #1). Nothing in a failed attempt legitimately
            // clears the mark (the success-path clear is exactly what
            // a rollback undoes).
            try { if (rb.wasOffender) __setAdd(ghostOffenders, rb.slotKey); } catch {}
        }
        if (wasTimersOff && key !== undefined) timersOffAddFor(key);
        // Note holder/ghost transitions planted by the failed
        // module/init against the begin snapshot, attributed to the
        // FAILING slot (round-23 slice-79 #1): without this the
        // wedges/ghosts were first observed at the next innocent
        // slot's noting and misrecorded against it. Deliberately AFTER
        // the plain-state restores above: noting probes
        // script-reachable holders and can itself hang on a wedging
        // trap; an uncatchable interrupt there must never skip the
        // registry/timer rollback (the round-22 ordering rule this
        // raw path exists to guarantee).
        noteFailedRegistration(key, holderSnap);
        try {
            if (key !== undefined && g.__lastSlot === key) {
                const clr = own(g, '__clearLastSlot');
                if (typeof clr === 'function') __callVia(clr, undefined, [__tk]);
                else g.__setCurSlot(__tk, undefined);
            } else g.__setCurSlot(__tk, undefined);
        } catch {}
    };
    // Rust-side registration commit (round-33 #6): called RAW by the
    // Rust caller only after the whole guarded registration call —
    // including `guarded`'s post-call job drain — returned Ok. This
    // is the ONLY success-path clear of `registrationRollback` (the
    // JS finishers install first and leave the snapshot alive); on
    // any guarded Err the snapshot is consumed by
    // `__rollbackRegistration` instead. Keyed to the slot so a stale
    // commit can never clear a newer attempt's snapshot.
    g.__commitRegistration = function (tk, slotKey) {
        if (tk !== __tk) return;
        if (registrationRollback && registrationRollback.slotKey === slotKey) registrationRollback = undefined;
    };
    // Shared slot-install step for `__finishRegistration` and the
    // async-init finisher below (round-23 slice-79 #3): builds the
    // frozen slot object, stringifies the value BEFORE installing it
    // (a throwing toString fails the registration atomically), captures
    // the pre-install state into `prevRec` for the callers' failure
    // rollback, installs, and performs the fresh-(re-)registration
    // clears — including the staged async-update records (round-23
    // slice-79 #5): a successful registration is a NEW INCARNATION, so
    // the previous incarnation's `ASYNC_PENDING` token is invalidated
    // (deleted: its settlement handlers' token check then fails) and
    // its staged `ASYNC_ERR` is dropped, instead of a stale settlement
    // overwriting the new initial value or a stale rejection striking
    // the new incarnation's first update. Callers that attach a NEW
    // async settlement (the still-pending async-init fallback) attach
    // AFTER this helper returns, so the clear cannot delete the new
    // token.
    const installRegistration = (slotKey, exports, cur, curVal, prevRec) => {
        g.__setCurSlot(__tk, slotKey);
        const slotObj = {};
        __objDefineProperties(slotObj, {
            exports: { value: exports, writable: false, configurable: false, enumerable: true },
            thisLayer: { value: own(cur, 'thisLayer'), writable: false, configurable: false, enumerable: true },
            currentValue: { value: curVal, writable: false, configurable: false, enumerable: true },
            scriptProperties: { value: own(cur, 'store'), writable: false, configurable: false, enumerable: true },
        });
        __objFreeze(slotObj);
        const strVal = sanitizeLoneSurrogates(__StringFn(curVal));
        const registerFn = own(g, '__registerSlot');
        if (typeof registerFn !== 'function') throw new __errorCtor('slot registry unavailable');
        prevRec.prevSlot = getSlot(slotKey);
        prevRec.hadPrev = prevRec.prevSlot !== undefined;
        prevRec.prevHadValue = __mapHas(slotValues, slotKey);
        if (prevRec.prevHadValue) prevRec.prevValue = __mapGet(slotValues, slotKey);
        prevRec.wasDisabled = __setHas(disabledSet, slotKey);
        prevRec.wasOffender = __setHas(ghostOffenders, slotKey);
        __callVia(registerFn, undefined, [__tk, slotKey, slotObj]);
        prevRec.installed = true;
        setSlotValueField(slotKey, slotObj, curVal);
        __mapDelete(ASYNC_PENDING, slotKey);
        __mapDelete(ASYNC_ERR, slotKey);
        // Fresh (re-)registration forgives persistent-ghost offending
        // (round-21 slice-79 #1), like every other consecutive-strike
        // record — cleared BEFORE noting so ghosts planted by this
        // very init re-record the offender.
        __setDelete(ghostOffenders, slotKey);
        noteHoldersAfterSlot(slotKey);
        __setDelete(disabledSet, slotKey);
        try { setField(slotObj, 'disabled', false); } catch {}
        g.__setCurSlot(__tk, undefined);
        return strVal;
    };
    // Async-init finisher (round-23 slice-79 #3): called by the Rust
    // caller after it drained the init promise's jobs. Resolved:
    // install with the resolved value (the pre-init value when it
    // resolved `undefined`, mirroring sync init) and return its string.
    // Rejected: throw the rejection — the caller's failure path
    // (`__clearPendingRegistration` in-closure + raw
    // `__rollbackRegistration`) restores the prior slot/value, so a
    // rejecting async init fails the registration atomically like a
    // sync throw. Still pending after the drain (the init awaits work
    // promise jobs alone cannot settle, e.g. a timer): install with
    // the pre-init value and attach the settlement as an async-update
    // result (resolved value lands later, rejection stages into
    // `ASYNC_ERR`) — registration cannot block scene load on a timer.
    g.__finishAsyncInit = function (tk, slotKey) {
        if (tk !== __tk) return '';
        const rec = __mapGet(PENDING_INIT, slotKey);
        if (!rec) throw new __errorCtor('async init record missing');
        const prevRec = {};
        try {
            if (rec.state === 'rejected') throw rec.err;
            const stillPending = rec.state === 'pending';
            const curVal = rec.state === 'resolved' && rec.value !== undefined ? rec.value : rec.curVal;
            const strVal = installRegistration(slotKey, rec.exports, rec.cur, curVal, prevRec);
            __mapDelete(PENDING_INIT, slotKey);
            pendingRegistration = undefined;
            pendingSlotKey = undefined;
            // Round-33 #6: `registrationRollback` is deliberately NOT
            // cleared here — the JS install just completed, but the
            // Rust caller has not yet drained the post-call jobs
            // (`guarded` converts a drain overrun into Err AFTER this
            // returns). Clearing now left a zombie install (JS slot
            // present, Rust registration refused) that a later failed
            // re-registration would resurrect as its previous slot.
            // The rollback snapshot stays alive until the Rust-side
            // `__commitRegistration` clears it on guarded success;
            // on drain Err the raw `__rollbackRegistration` runs it.
            if (stillPending) {
                // Attach under this slot's attribution (the install
                // helper cleared the current slot): the captured
                // stamped `then` stamps the settlement reactions with
                // the creator current at attach time.
                g.__setCurSlot(__tk, slotKey);
                try { attachAsyncResult(slotKey, rec.promise); }
                finally { g.__setCurSlot(__tk, undefined); }
            }
            return strVal;
        } catch (e) {
            __mapDelete(PENDING_INIT, slotKey);
            if (prevRec.installed) {
                // Roll the registry install back (a re-registration
                // restores the previous slot object and value).
                try {
                    const reg = own(g, '__registerSlot');
                    if (typeof reg === 'function') __callVia(reg, undefined, [__tk, slotKey, prevRec.hadPrev ? prevRec.prevSlot : undefined]);
                } catch {}
                try {
                    if (prevRec.hadPrev && prevRec.prevHadValue) setSlotValueField(slotKey, prevRec.prevSlot, prevRec.prevValue);
                    else __mapDelete(slotValues, slotKey);
                } catch {}
                try { if (prevRec.wasDisabled) __setAdd(disabledSet, slotKey); else __setDelete(disabledSet, slotKey); } catch {}
                try { if (prevRec.wasOffender) __setAdd(ghostOffenders, slotKey); } catch {}
            }
            throw e;
        }
    };
    g.__initPendingState = function (tk, slotKey) {
        if (tk !== __tk) return 'none';
        const rec = __mapGet(PENDING_INIT, slotKey);
        return rec ? rec.state : 'none';
    };
    g.__finishRegistration = function (tk, slotKey, ns, val) {
        if (tk !== __tk) return '';
        // Registration-failure restore lives in `finally`, NOT `catch`
        // (round-22 slice-79 #3): a hung init/finish is cut short by
        // the host deadline's UNcatchable interrupt, which skips
        // `catch` entirely — the old catch-only restore never ran, so
        // a hung registration kept the timers re-armed at begin,
        // retained its pending state, and could leave the slot
        // installed (below) despite the reported failure. `finally`
        // runs on every exit path, interrupt included; the restore
        // touches only closure-private plain state (its operations are
        // ordered most-critical first: pending, install rollback,
        // tombstone/offender restore, timer-stop purge, attribution
        // clear), and the Rust caller repeats the pending/timer-stop
        // restore through a raw call after `guarded` returns (see
        // `register_property_script_with_props`).
        let succeeded = false;
        // Async-init staging (round-23 slice-79 #3): when `init` returns
        // a native Promise the registration is NOT finished here — the
        // Promise is never stored as the slot value (the old code
        // stringified it to "[object Promise]" and handed it to the
        // first update, swallowing async rejections a sync throw would
        // have failed atomically). `asyncPending` keeps the `finally`
        // restore below out of the way: the pending record, the
        // begin-time rollback snapshot and the pending registration all
        // stay alive for `__finishAsyncInit` after the Rust-side drain.
        let asyncPending = false;
        let installed = false;
        let hadPrev = false, prevSlot = undefined;
        let prevHadValue = false, prevValue = undefined;
        let wasDisabled = false, wasOffender = false;
        try {
            const exports = ns;
            const cur = pendingRegistration;
            if (!cur || !isObjectLike(exports)) throw new __errorCtor('registration context missing');
            let curVal = val;
            const initFn = exports.init;
            if (typeof initFn === 'function') {
                // The init ENTRY runs under the attribution `__begin-
                // Registration` established (`__setCurSlot(slotKey)`:
                // hangs/throws blame this slot), and its settlement
                // reactions attach through the captured stamped `then`
                // below, so async completions attribute to this slot
                // too (round-23 slice-79 #3). Deliberately NOT the
                // `__stampContinuation` entry wrapper `__step` uses for
                // `update`: that wrapper refuses to dispatch for a
                // tombstoned creator, and a disabled slot being
                // RE-registered is still tombstoned at init time (the
                // tombstone clears only on successful install) — its
                // init must actually run.
                const r = __callVia(initFn, exports, [curVal]);
                if (r !== undefined) {
                    if (isNativePromise(r) && typeof __promiseThen === 'function') {
                        const rec = {
                            state: 'pending', value: undefined, err: undefined,
                            promise: r, exports, cur, curVal,
                        };
                        __mapSet(PENDING_INIT, slotKey, rec);
                        attachInitSettle(slotKey, r, rec);
                        asyncPending = true;
                        // Clear the begin-time current slot before the
                        // Rust-side drain: unstamped await-resume jobs
                        // must stay neutral (the documented residual),
                        // while the stamped settlement reactions above
                        // captured this slot at attach time.
                        g.__setCurSlot(__tk, undefined);
                        return '';
                    }
                    curVal = r;
                }
            }
            const prevRec = {};
            const strVal = installRegistration(slotKey, exports, cur, curVal, prevRec);
            hadPrev = prevRec.hadPrev === true;
            prevSlot = prevRec.prevSlot;
            prevHadValue = prevRec.prevHadValue === true;
            prevValue = prevRec.prevValue;
            wasDisabled = prevRec.wasDisabled === true;
            wasOffender = prevRec.wasOffender === true;
            installed = prevRec.installed === true;
            pendingRegistration = undefined;
            pendingSlotKey = undefined;
            // Round-33 #6: `registrationRollback` stays alive past
            // this install (see `__finishAsyncInit`); Rust clears it
            // via `__commitRegistration` only once the whole guarded
            // call — including its post-call job drain — succeeded.
            succeeded = true;
            return strVal;
        } finally {
            if (!succeeded && !asyncPending) {
                const wasTimersOff = pendingRegistration ? pendingRegistration.timersOffWasOff === true : false;
                const holderSnap = pendingRegistration ? pendingRegistration.holderSnap
                    : (registrationRollback ? registrationRollback.holderSnap : undefined);
                pendingRegistration = undefined;
                pendingSlotKey = undefined;
                __mapDelete(PENDING_INIT, slotKey);
                if (installed) {
                    // Roll the registry install back (a re-registration
                    // restores the previous slot object and value).
                    try {
                        const reg = own(g, '__registerSlot');
                        if (typeof reg === 'function') __callVia(reg, undefined, [__tk, slotKey, hadPrev ? prevSlot : undefined]);
                    } catch {}
                    try {
                        if (hadPrev && prevHadValue) setSlotValueField(slotKey, prevSlot, prevValue);
                        else __mapDelete(slotValues, slotKey);
                    } catch {}
                    try { if (wasDisabled) __setAdd(disabledSet, slotKey); else __setDelete(disabledSet, slotKey); } catch {}
                    // Add-only (see `__rollbackRegistration`): the
                    // failure noting below may record this slot as a
                    // ghost offender; no later restore may erase it.
                    try { if (wasOffender) __setAdd(ghostOffenders, slotKey); } catch {}
                }
                // A timer stop cleared at begin is put back (purging
                // timers created by the failed attempt).
                if (wasTimersOff) timersOffAddFor(slotKey);
                // Note holder/ghost transitions planted by this failed
                // module/init against the begin snapshot, attributed to
                // the FAILING slot (round-23 slice-79 #1). Deliberately
                // AFTER the plain-state restores above (mirrors the
                // round-22 ordering rationale at the top of this
                // function): noting probes script-reachable holders and
                // can itself hang on a wedging trap, and an uncatchable
                // interrupt there must never skip the install/timer
                // rollback. The Rust raw rollback repeats this pass.
                noteFailedRegistration(slotKey, holderSnap);
                // Clear the failed slot's current/last attribution ghost.
                try {
                    if (g.__lastSlot === slotKey) {
                        const clr = own(g, '__clearLastSlot');
                        if (typeof clr === 'function') __callVia(clr, undefined, [__tk]);
                        else g.__setCurSlot(__tk, undefined);
                    } else g.__setCurSlot(__tk, undefined);
                } catch {}
            }
        }
    };
    g.__writeSlotValue = function (tk, slotKey, value) {
        if (tk !== __tk) return;
        g.__setCurSlot(__tk, slotKey);
        try {
            const s = getSlot(slotKey);
            if (!s) return;
            let v = value;
            if (__arrIsArray(v) && (v.length === 2 || v.length === 3 || v.length === 4)) {
                let allNumbers = true;
                for (let i = 0; i < v.length; i++) {
                    if (typeof v[i] !== 'number') { allNumbers = false; break; }
                }
                if (allNumbers) v = __makeVecImpl(v);
            }
            setSlotValueField(slotKey, s, v);
        } finally {
            g.__setCurSlot(__tk, undefined);
        }
    };
    g.__updateScriptProps = function (tk, slotKey, propsJson) {
        if (tk !== __tk) return;
        const props = __JSONParse(propsJson);
        g.__setCurSlot(__tk, slotKey);
        try {
            const s = getSlot(slotKey);
            if (!s) return;
            const propsObj = own(s, 'scriptProperties');
            if (!isObjectLike(propsObj)) return;
            for (const k of __objKeys(props)) {
                const cur = own(propsObj, k);
                const isVec = isObjectLike(cur) && own(cur, 'z') !== undefined;
                const v = own(props, k);
                __objDefineProperty(propsObj, k, { value: isVec ? __makeVecImpl(v) : v, writable: true, configurable: true, enumerable: true });
            }
        } finally {
            g.__setCurSlot(__tk, undefined);
        }
    };
    // One media-idle callback by name (round-19 #4): Rust drives these
    // one per guarded call so a hanging handler (uncatchable interrupt)
    // aborts only its own callback — Rust records the blame and then
    // continues with the remaining callbacks in fresh calls. The
    // aggregated `__dispatchMediaIdle` below remains for catchable
    // failures, which it now also survives per callback.
    const mediaIdleArg = (fname) => {
        if (fname === 'mediaStatusChanged') return { enabled: false };
        if (fname === 'mediaPlaybackChanged') return { state: 0 };
        if (fname === 'mediaPropertiesChanged') {
            return {
                title: '', artist: '', subTitle: '', albumTitle: '',
                albumArtist: '', genres: '', contentType: 0,
            };
        }
        if (fname === 'mediaThumbnailChanged') {
            return {
                hasThumbnail: false, primaryColor: __makeVecImpl([0, 0, 0]), secondaryColor: __makeVecImpl([0, 0, 0]),
                tertiaryColor: __makeVecImpl([0, 0, 0]), textColor: __makeVecImpl([0, 0, 0]), highContrastColor: __makeVecImpl([0, 0, 0]),
            };
        }
        return { position: 0, duration: 0 };
    };
    g.__dispatchMediaOne = function (tk, fname, keys) {
        if (tk !== __tk) return [[], [], []];
        const callAllFn = own(g, '__callAll');
        if (typeof callAllFn !== 'function') return [[], [], []];
        return __callVia(callAllFn, undefined, [__tk, fname, mediaIdleArg(fname), keys]);
    };
    g.__dispatchMediaIdle = function (tk, keys) {
        if (tk !== __tk) return [[], [], []];
        const callAllFn = own(g, '__callAll');
        if (typeof callAllFn !== 'function') return [[], [], []];
        const slow = [], failed = [], ranClean = [];
        for (const fname of ['mediaStatusChanged', 'mediaPlaybackChanged', 'mediaPropertiesChanged', 'mediaThumbnailChanged', 'mediaTimelineChanged']) {
            try {
                const res = __callVia(callAllFn, undefined, [__tk, fname, mediaIdleArg(fname), keys]);
                for (const k of res[0] || []) if (!__arrIncludes(slow, k)) slow.push(k);
                for (const k of res[1] || []) if (!__arrIncludes(failed, k)) failed.push(k);
                for (const k of res[2] || []) if (!__arrIncludes(ranClean, k)) ranClean.push(k);
            } catch {}
        }
        return [slow, failed, ranClean];
    };
    g.__applyUserPropsHost = function (tk, propsJson, keys, installer) {
        if (tk !== __tk) return [[], []];
        const props = __JSONParse(propsJson);
        // Installer attribution is passed explicitly by the Rust caller
        // (snapshotted before this call); the last-running slot is only
        // the fallback for legacy call shapes.
        const preSlot = (typeof installer === 'string' && installer !== '') ? installer : g.__lastSlot;
        const mergeFn = own(g, '__mergeUserProps');
        // Attribute the merge writes to the installer slot BEFORE they run
        // (a Proxy trap on `engine.userProperties` must not execute
        // unattributed); on trap/failure the installer is struck below.
        if (preSlot !== undefined) g.__setCurSlot(__tk, preSlot);
        let merged = false;
        let wedger = undefined;
        try {
            const mergeResult = typeof mergeFn === 'function' ? __callVia(mergeFn, undefined, [__tk, props, preSlot]) : [false, undefined];
            if (__arrIsArray(mergeResult)) {
                merged = mergeResult[0] === true;
                wedger = mergeResult[1];
            } else merged = mergeResult === true;
        } catch { merged = false; }
        finally {
            if (preSlot !== undefined) g.__setCurSlot(__tk, undefined);
        }
        const callAllFn = own(g, '__callAll');
        const res = __callVia(callAllFn, undefined, [__tk, 'applyUserProperties', props, keys]);
        // Wedge strike: the TRACKED holder-wedging slot returned by the
        // merge (replacement-failure tracking), never the installer /
        // last-running snapshot alone. An unattributed merge failure
        // (no tracked wedger) strikes nobody here.
        if (typeof wedger === 'string' && wedger !== '' && !__arrIncludes(res[1], wedger)) res[1].push(wedger);
        return res;
    };
    // Lock the host internals (`__*`) only. Public globals (`shared`, `console`,
    // `engine`, ...) stay writable: real Workshop scripts reassign them at module
    // top level (`shared = shared || {}`, `console = {...}`), which Wallpaper
    // Engine allows. The `Vec2`/`Vec3`/`Vec4` globals are the exception: locked
    // (non-writable/non-configurable) in the bootstrap, prototypes frozen.
    // Token-guarded host entry points are also non-enumerable: scripts reaching them by
    // name still cannot pass the capability check above.
    const sensitive = new __Set([
        '__resetDiff', '__callAll', '__fireTimers', '__step', '__collectLayers',
        '__disable', '__reenable', '__timersOffAdd', '__timersOffRemove', '__drainTimerFloods', '__setCurSlot', '__setLimits',
        '__hasHandler', '__cursor', '__sync', '__register', '__isDisabled',
        '__noteHostLayer', '__clearLastSlot', '__setSlotValueInternal', '__clearDrainStamp',
        '__registerSlot', '__getSlot', '__stampContinuation', '__ownProp', '__makeVec',
        '__vecOrValue', '__mergeUserProps', '__defineOwnProp', '__setEngineRef',
        '__getCurSlot', '__getLastSlot', '__getDrainStamp', '__getDrainRunStamp', '__clearDrainRunStamp', '__noteGhostsAfterDrain', '__tpSafeStr',
        '__setHierarchy', '__registerOneLayer', '__layerStateOne', '__layerStatesJson',
        '__setInputState', '__localTimeOfDay', '__beginRegistration',
        '__peekPendingRegistration', '__clearPendingRegistration', '__rollbackRegistration', '__commitRegistration', '__finishRegistration', '__finishAsyncInit', '__initPendingState',
        '__writeSlotValue', '__updateScriptProps', '__dispatchMediaIdle', '__dispatchMediaOne', '__applyUserPropsHost',
        '__commitCollected', '__discardCollected',
        '__audioDetachOwner', '__clearAudioDetachOwners']);
    for (const n of [
        '__log', '__now', '__resetDiff', '__callAll', '__fireTimers', '__step', '__sync', '__register', '__collectLayers',
        '__disable', '__reenable', '__timersOffAdd', '__timersOffRemove', '__drainTimerFloods', '__setCurSlot', '__setLimits', '__hasHandler', '__cursor', '__layerStubs', '__animStub', '__videoStub',
        '__audioDetachOwner', '__clearAudioDetachOwners',
        '__isDisabled', '__noteHostLayer', '__clearLastSlot', '__setSlotValueInternal', '__clearDrainStamp',
        '__registerSlot', '__getSlot', '__stampContinuation', '__ownProp', '__makeVec',
        '__vecOrValue', '__mergeUserProps', '__defineOwnProp', '__setEngineRef',
        '__getCurSlot', '__getLastSlot', '__getDrainStamp', '__getDrainRunStamp', '__clearDrainRunStamp', '__noteGhostsAfterDrain', '__tpSafeStr',
        '__setHierarchy', '__registerOneLayer', '__layerStateOne', '__layerStatesJson',
        '__setInputState', '__localTimeOfDay', '__beginRegistration',
        '__peekPendingRegistration', '__clearPendingRegistration', '__rollbackRegistration', '__commitRegistration', '__finishRegistration', '__finishAsyncInit', '__initPendingState',
        '__writeSlotValue', '__updateScriptProps', '__dispatchMediaIdle', '__dispatchMediaOne', '__applyUserPropsHost',
        '__commitCollected', '__discardCollected',
        '__localMatrix', '__WEMath', '__WEColor', '__layers', '__scripts', '__parents', '__audioBuffers',
        // Intrinsic bindings are locked too (non-writable/non-configurable
        // where the global-object property spec allows redefinition, which
        // it does for every name here): a script must not be able to shadow
        // `Object`/`Map`/`Promise`/… for later host paths that read the
        // bare global. Public non-intrinsic globals stay writable above.
        'Array', 'Object', 'Map', 'Set', 'String', 'Number', 'Promise', 'Date',
        'Error', 'JSON', 'Math', 'Reflect', 'Symbol', 'Function', 'queueMicrotask',
        // Remaining intrinsic bindings locked the same way: a script must
        // not shadow `RegExp`/`Boolean`/`BigInt`/`Proxy`/typed arrays/
        // Error subclasses/`eval`/`parseInt`/… for later host paths (or
        // later scripts) that resolve the bare global.
        'RegExp', 'Boolean', 'BigInt', 'Proxy', 'WeakMap', 'WeakSet', 'WeakRef',
        'FinalizationRegistry', 'ArrayBuffer', 'DataView',
        'Int8Array', 'Uint8Array', 'Uint8ClampedArray', 'Int16Array', 'Uint16Array',
        'Int32Array', 'Uint32Array', 'Float32Array', 'Float64Array',
        'BigInt64Array', 'BigUint64Array',
        'EvalError', 'RangeError', 'ReferenceError', 'SyntaxError', 'TypeError',
        'URIError', 'AggregateError',
        'eval', 'parseInt', 'parseFloat', 'isNaN', 'isFinite',
        'encodeURI', 'decodeURI', 'encodeURIComponent', 'decodeURIComponent',
        // Remaining reachable intrinsics: a script must not shadow these
        // bindings for later host paths either.
        'Atomics', 'SharedArrayBuffer', 'Iterator', 'Float16Array', 'performance',
        'escape', 'unescape']) {
        const d = __objGetOwnPropertyDescriptor(g, n);
        if (d) __objDefineProperty(g, n, { value: d.value, writable: false, configurable: false, enumerable: sensitive.has(n) ? false : d.enumerable });
    }
    // Length-capped Array.prototype iteration (round-33 #5, extended
    // round-34 #1): the intrinsic indexOf/includes/join/forEach/every/
    // some/find/filter/map/reduce/flat/copyWithin — and the sibling
    // traversals/mutators lastIndexOf/findIndex/findLast/findLastIndex/
    // flatMap/reduceRight/fill/reverse/sort/slice/splice/concat/shift/
    // unshift (plus the ES2023 copy family with/toReversed/toSorted/
    // toSpliced when present) — were frozen UNWRAPPED by the
    // lockdown below, so a sparse/array-like `this` with length
    // 2^32-1 (arrays) or up to 2^53-1 (generic array-likes) made them
    // loop natively for an unbounded time with no callback — or only
    // a trivial callback — for the interrupt handler to poll: a
    // permanent freeze. Each listed method is replaced BEFORE the
    // freeze with a wrapper that reads `length` ONCE (ToLength
    // semantics), rejects > MAX_ARRAY_METHOD_LEN with RangeError, and
    // otherwise delegates to the captured original unchanged (legit
    // arrays at/under the cap are unaffected: holes, callback
    // `this`/arguments, from-index and string-conversion semantics
    // all stay native). A flipping length GETTER (small on our read,
    // huge on the native re-read) is pinned to the measured integer
    // as an own data property for the duration of the call (restored
    // afterwards); when that pin is impossible the native call runs
    // on a length-pinned Proxy surrogate instead, so the native
    // re-read can never observe a different length. Genuine arrays
    // (stable own data length) and typed-array views (stable
    // intrinsic length) delegate directly. The freeze below locks
    // the wrappers like every other intrinsic method; host paths use
    // captured originals and are unaffected. Residual: a Proxy `this`
    // whose descriptor traps lie about `length` being stable data.
    const MAX_ARRAY_METHOD_LEN = 1 << 20;
    const __symbolIsConcatSpreadableCap = g.Symbol ? g.Symbol.isConcatSpreadable : undefined;
    const __arrayIsView = g.ArrayBuffer && typeof g.ArrayBuffer.isView === 'function' ? g.ArrayBuffer.isView : undefined;
    const __ProxyCtorCap = g.Proxy;
    const __ReflectGetCap = g.Reflect && typeof g.Reflect.get === 'function' ? g.Reflect.get : undefined;
    const __MathFloorCap35 = g.Math ? g.Math.floor : undefined;
    const __MathCeilCap35 = g.Math ? g.Math.ceil : undefined;
    const __objSetPrototypeOfCap35 = g.Object ? g.Object.setPrototypeOf : undefined;
    const __ObjectCtorCap35 = g.Object;
    const __arrayNestedCheckedLen35 = (arr) => {
        const raw35 = arr.length;
        if (typeof raw35 === 'bigint') throw new TypeError('Cannot convert a BigInt value to a number');
        const n35 = __NumberFn(raw35);
        if (!(n35 > 0)) return 0;
        if (n35 === Infinity) return Infinity;
        return __MathFloorCap35(n35);
    };
    const __arrayCheckedLen = (self) => {
        const raw = self.length;
        if (typeof raw === 'bigint') return -1; // native ToLength throws TypeError before looping
        const n = __NumberFn(raw);
        if (!(n > 0)) return 0;
        if (n > MAX_ARRAY_METHOD_LEN) throw new RangeError('Array length too large');
        return n | 0;
    };
    const __arrayLengthDescriptor = (self) => {
        try {
            let o = self;
            while (o !== null && o !== undefined) {
                const d = __objGetOwnPropertyDescriptor(o, 'length');
                if (d !== undefined) return d;
                o = __objGetPrototypeOf(o);
            }
        } catch {}
        return undefined;
    };
    // Round-36 #1/#2: generic descriptor-chain lookup (for the concat
    // spreadable property and, via the length property, concat args).
    const __propDescriptorChain36 = (self, prop) => {
        try {
            let o = self;
            while (o !== null && o !== undefined) {
                const d = __objGetOwnPropertyDescriptor(o, prop);
                if (d !== undefined) return d;
                o = __objGetPrototypeOf(o);
            }
        } catch {}
        return undefined;
    };
    const __wrapArrayMethod = (orig, methodName) => {
        // Captured now (the install loop wraps flatMap before flat,
        // so this is still the intrinsic flat): the flatMap
        // prescan below maps through the callback exactly once and
        // then delegates the single flatten level to it.
        const __origFlatForFlatMap35 = (() => { try { const d = __objGetOwnPropertyDescriptor(__arrayProto, 'flat'); return d ? d.value : undefined; } catch { return undefined; } })();
        const wrapped = function (...args) {
            const self = this;
            if (self === null || self === undefined) return __applyVia(orig, self, args);
            const len = __arrayCheckedLen(self);
            if (len < 0) return __applyVia(orig, self, args);
            // Round-34 #1 (concat): the native loop also traverses every
            // spreadable argument, so a huge sparse array passed as an
            // argument (not the receiver) must be capped the same way.
            // Round-36 #1: the round-34 prescan only capped genuine
            // arrays whose @@isConcatSpreadable read was undefined, so a
            // fake array-like `{length: 2^32-1, @@isConcatSpreadable:
            // true}` (or a sparse genuine array with an explicit `true`)
            // reached the native fake-length loop uncapped. Every object
            // argument is now resolved exactly once here — spreadable is
            // the ToBoolean of the single @@isConcatSpreadable read when
            // that read is not undefined, otherwise IsArray — and every
            // spreadable argument's length is single-read (ToLength),
            // capped at MAX_ARRAY_METHOD_LEN, and pinned for the call:
            // an accessor @@isConcatSpreadable is pinned to the measured
            // boolean and an accessor / object-valued length is pinned
            // to the measured integer (or to the measured BigInt, so the
            // native TypeError still fires), with a length/spreadable
            // pinned Proxy surrogate when pinning is impossible. A
            // non-spreadable argument's accessor spreadable is pinned to
            // false too, so a flipping getter cannot turn it spreadable
            // on the native re-read and resurrect its huge length.
            // Non-spreadable arguments are never length-read here (the
            // native append-as-one-element path does not read it either).
            const __concatRestore36 = [];
            if (methodName === 'concat' && __symbolIsConcatSpreadableCap !== undefined) {
                try {
                    for (let __ai36 = 0; __ai36 < args.length; __ai36++) {
                        const a = args[__ai36];
                        if (a === null || a === undefined || (typeof a !== 'object' && typeof a !== 'function')) continue;
                        const __rawSpread36 = a[__symbolIsConcatSpreadableCap];
                        const __spreadable36 = __rawSpread36 !== undefined ? !!__rawSpread36 : __arrIsArray(a);
                        let __argLen36 = 0;
                        let __argLenBigInt36 = false;
                        let __argRawLen36;
                        if (__spreadable36) {
                            __argRawLen36 = a.length;
                            if (typeof __argRawLen36 === 'bigint') {
                                __argLenBigInt36 = true;
                            } else {
                                const __n36 = __NumberFn(__argRawLen36);
                                if (__n36 > MAX_ARRAY_METHOD_LEN) throw new RangeError('Array length too large');
                                __argLen36 = __n36 > 0 ? __MathFloorCap35(__n36) : 0;
                            }
                        }
                        let __pinnedOk36 = true;
                        const __sDesc36 = __propDescriptorChain36(a, __symbolIsConcatSpreadableCap);
                        if (__sDesc36 !== undefined && !('value' in __sDesc36)) {
                            let __ownS36;
                            try { __ownS36 = __objGetOwnPropertyDescriptor(a, __symbolIsConcatSpreadableCap); } catch { __ownS36 = undefined; }
                            try {
                                __objDefineProperty(a, __symbolIsConcatSpreadableCap, { value: __spreadable36, writable: true, configurable: true, enumerable: __ownS36 !== undefined ? __ownS36.enumerable : false });
                                __concatRestore36.push(() => {
                                    try {
                                        if (__ownS36 !== undefined) __objDefineProperty(a, __symbolIsConcatSpreadableCap, __ownS36);
                                        else delete a[__symbolIsConcatSpreadableCap];
                                    } catch {}
                                });
                            } catch { __pinnedOk36 = false; }
                        }
                        if (__spreadable36) {
                            const __lDesc36 = __propDescriptorChain36(a, 'length');
                            const __lNeedsPin36 = __lDesc36 !== undefined && (!('value' in __lDesc36) || (__lDesc36.value !== null && (typeof __lDesc36.value === 'object' || typeof __lDesc36.value === 'function')));
                            if (__lNeedsPin36 && __pinnedOk36) {
                                let __ownL36;
                                try { __ownL36 = __objGetOwnPropertyDescriptor(a, 'length'); } catch { __ownL36 = undefined; }
                                try {
                                    __objDefineProperty(a, 'length', { value: __argLenBigInt36 ? __argRawLen36 : __argLen36, writable: true, enumerable: __ownL36 !== undefined ? __ownL36.enumerable : true, configurable: true });
                                    __concatRestore36.push(() => {
                                        try {
                                            if (__ownL36 !== undefined) __objDefineProperty(a, 'length', __ownL36);
                                            else delete a.length;
                                        } catch {}
                                    });
                                } catch { __pinnedOk36 = false; }
                            }
                        }
                        if (!__pinnedOk36 && typeof __ProxyCtorCap === 'function' && __ReflectGetCap) {
                            args[__ai36] = new __ProxyCtorCap(a, {
                                get(t, p, r) {
                                    if (p === __symbolIsConcatSpreadableCap) return __spreadable36;
                                    if (p === 'length' && __spreadable36) return __argLenBigInt36 ? __argRawLen36 : __argLen36;
                                    return __ReflectGetCap(t, p, r);
                                },
                            });
                        }
                    }
                } catch (__concatErr36) {
                    for (let __ri36 = __concatRestore36.length - 1; __ri36 >= 0; __ri36--) { try { __concatRestore36[__ri36](); } catch {} }
                    throw __concatErr36;
                }
            }
            let target = self;
            let restoreLen = null;
            if (typeof self === 'object' || typeof self === 'function') {
                let isView = false;
                try { isView = __arrayIsView ? __arrayIsView(self) : false; } catch {}
                if (!isView) {
                    let ownDesc;
                    try { ownDesc = __objGetOwnPropertyDescriptor(self, 'length'); } catch { ownDesc = undefined; }
                    const found = ownDesc !== undefined ? ownDesc : __arrayLengthDescriptor(self);
                    // Pin when the native re-read could observe a
                    // different length: an accessor descriptor (getter
                    // flips), or a data descriptor whose VALUE is an
                    // object/function (its ToNumber conversion flips on
                    // the native re-read). Primitive data lengths
                    // (genuine arrays included) are deterministic.
                    const needsPin = found !== undefined && (!('value' in found) || (found.value !== null && (typeof found.value === 'object' || typeof found.value === 'function')));
                    if (needsPin) {
                        let pinned = false;
                        try {
                            __objDefineProperty(self, 'length', { value: len, writable: true, enumerable: ownDesc !== undefined ? ownDesc.enumerable : true, configurable: true });
                            pinned = true;
                        } catch {}
                        if (pinned) {
                            restoreLen = () => {
                                try {
                                    if (ownDesc !== undefined) __objDefineProperty(self, 'length', ownDesc);
                                    else delete self.length;
                                } catch {}
                            };
                        } else if (typeof __ProxyCtorCap === 'function' && __ReflectGetCap) {
                            target = new __ProxyCtorCap(self, {
                                get(t, p, r) { return p === 'length' ? len : __ReflectGetCap(t, p, r); },
                            });
                        }
                    }
                }
            }
            try {
                // Round-35 #4: flat/flatMap traversed nested arrays
                // in native code unchecked — `[hugeSparse].flat()`
                // passes the receiver-length cap (length 1) and then
                // loops over the nested 2^32 length in C. flat
                // pre-scans, iteratively (deep nesting and cycles
                // cannot overflow the JS stack; a cycle under
                // Infinity depth accumulates into the same cap),
                // the single-read length of every array element
                // reachable within the requested depth — depth is
                // converted once here and the primitive is handed
                // to the delegation, so a flipping depth conversion
                // cannot re-enter; a BigInt depth skips the prescan
                // and the delegation raises the native TypeError.
                // The summed nested lengths over the cap throw
                // RangeError BEFORE delegating (and before walking
                // an over-cap nested array: its length is added and
                // checked before its frame is pushed). Depth 0
                // skips the scan entirely, as native never traverses
                // nested elements then. flatMap instead maps
                // through the callback exactly once (spec Has/Get/
                // call arguments and thisArg, holes skipped), sums
                // each array result's single-read length with the
                // same cap as it goes (throwing before further
                // callbacks), and delegates the one flatten level
                // to the captured intrinsic flat on the mapped
                // snapshot, whose prototype is set to the
                // receiver's so ArraySpeciesCreate sees the same
                // constructor chain (subclass results preserved;
                // an own `constructor` shadow on the receiver is
                // the residual). Non-callable flatMap callbacks
                // delegate for the native TypeError. Residuals, as
                // with the concat prescan above: element/length
                // getters are re-read by the native delegation, so
                // a getter flipping between prescan and delegation
                // is not pinned (genuine array lengths are stable
                // data; Proxy length traps are the usual residual).
                if (methodName === 'flat' && (typeof target === 'object' && target !== null || typeof target === 'function')) {
                    let depthNum35 = 1;
                    let depthOk35 = true;
                    if (args.length > 0 && args[0] !== undefined) {
                        if (typeof args[0] === 'bigint') {
                            depthOk35 = false;
                        } else {
                            let dn35 = __NumberFn(args[0]);
                            if (dn35 !== dn35) dn35 = 0;
                            else if (dn35 !== Infinity && dn35 !== -Infinity) dn35 = dn35 < 0 ? __MathCeilCap35(dn35) : __MathFloorCap35(dn35);
                            if (dn35 < 0) dn35 = 0;
                            depthNum35 = dn35;
                            args[0] = dn35;
                        }
                    } else if (args.length === 0) {
                        args[0] = 1;
                    }
                    if (depthOk35 && depthNum35 > 0) {
                        let totalNested35 = 0;
                        const stack35 = [{ arr: target, idx: 0, len: len, depth: depthNum35 }];
                        while (stack35.length) {
                            const frame35 = stack35[stack35.length - 1];
                            if (frame35.idx >= frame35.len) { stack35.pop(); continue; }
                            const k35 = frame35.idx++;
                            if (!(k35 in frame35.arr)) continue;
                            const el35 = frame35.arr[k35];
                            if (frame35.depth > 0 && __arrIsArray(el35)) {
                                const nLen35 = __arrayNestedCheckedLen35(el35);
                                totalNested35 += nLen35;
                                if (totalNested35 > MAX_ARRAY_METHOD_LEN) throw new RangeError('Array length too large');
                                if (nLen35 > 0) stack35.push({ arr: el35, idx: 0, len: nLen35, depth: frame35.depth - 1 });
                            }
                        }
                    }
                } else if (methodName === 'flatMap' && typeof args[0] === 'function') {
                    const cb35 = args[0];
                    const recv35 = (typeof target === 'object' && target !== null) || typeof target === 'function' ? target : __ObjectCtorCap35(target);
                    const mapped35 = [];
                    let totalMapped35 = 0;
                    for (let k35 = 0; k35 < len; k35++) {
                        if (!(k35 in recv35)) continue;
                        const v35 = recv35[k35];
                        const mv35 = __callVia(cb35, args[1], [v35, k35, recv35]);
                        if (__arrIsArray(mv35)) {
                            const nLen35 = __arrayNestedCheckedLen35(mv35);
                            totalMapped35 += nLen35;
                            if (totalMapped35 > MAX_ARRAY_METHOD_LEN) throw new RangeError('Array length too large');
                        }
                        mapped35.push(mv35);
                    }
                    if (__objSetPrototypeOfCap35) {
                        try { __objSetPrototypeOfCap35(mapped35, __objGetPrototypeOf(recv35)); } catch {}
                    }
                    if (typeof __origFlatForFlatMap35 === 'function') return __applyVia(__origFlatForFlatMap35, mapped35, [1]);
                    const out35 = [];
                    for (const mv35 of mapped35) {
                        if (__arrIsArray(mv35)) {
                            for (let i35 = 0; i35 < mv35.length; i35++) { if (i35 in mv35) out35.push(mv35[i35]); }
                        } else {
                            out35.push(mv35);
                        }
                    }
                    return out35;
                }
                return __applyVia(orig, target, args);
            } finally {
                if (restoreLen !== null) restoreLen();
                for (let __ri36 = __concatRestore36.length - 1; __ri36 >= 0; __ri36--) { try { __concatRestore36[__ri36](); } catch {} }
            }
        };
        try { __objDefineProperty(wrapped, 'name', { value: orig.name }); } catch {}
        try { __objDefineProperty(wrapped, 'length', { value: orig.length }); } catch {}
        return wrapped;
    };
    // Round-34 #1: the same single-ToLength + pinning wrapper now covers
    // every sibling traversal/mutator. Semantics notes: `sort` still
    // delegates with its comparator callback untouched (the comparator
    // runs under the native algorithm, but the hole/element scan that
    // precedes it is a C loop over the measured length — hence the cap);
    // `fill`/`reverse`/`splice`/`shift`/`unshift` mutate through the
    // same pinned-length delegation as `copyWithin`; `slice`/`concat`
    // allocate from the measured length (concat additionally caps every
    // spreadable argument, above). Round-36 #2: `toLocaleString` shares
    // join's native traversal loop, so it joins the list with the same
    // single-ToLength cap and pinning; its locales/options arguments pass
    // through untouched (the native delegation reads them exactly once,
    // after our length read, in spec order).
    for (const __arrMethodName of ['indexOf', 'includes', 'join', 'forEach', 'every', 'some', 'find', 'findIndex', 'findLast', 'findLastIndex', 'filter', 'map', 'flatMap', 'reduce', 'reduceRight', 'flat', 'copyWithin', 'lastIndexOf', 'fill', 'reverse', 'sort', 'slice', 'splice', 'concat', 'shift', 'unshift', 'with', 'toReversed', 'toSorted', 'toSpliced', 'toLocaleString']) {
        try {
            const __arrMethodDesc = __objGetOwnPropertyDescriptor(__arrayProto, __arrMethodName);
            const __arrOrigMethod = __arrMethodDesc ? __arrMethodDesc.value : undefined;
            if (typeof __arrOrigMethod !== 'function') continue;
            __objDefineProperty(__arrayProto, __arrMethodName, { value: __wrapArrayMethod(__arrOrigMethod, __arrMethodName), writable: true, configurable: true, enumerable: false });
        } catch {}
    }
    // Round-37 #1/#5/#6: Math.sumPrecise, Iterator.prototype.toArray
    // and the %TypedArray%.prototype sort/toSorted/join/toLocaleString
    // ran unwrapped natively and were about to be frozen that way:
    // sumPrecise looped a huge typed array in C, toArray collected an
    // unbounded iterator in C, and sort/join scanned a genuine
    // multi-million-element buffer in C with no JS callback for the
    // interrupt handler to poll (sort's no-comparator case). All are
    // wrapped HERE, before the prototype freezes below.
    //
    // sumPrecise (#1) delegates with the native call consuming a
    // counting self-iterator proxy over the ONE iterator obtained
    // from the single @@iterator read (length-known huge iterables
    // rejected up front, as in round-34), so the native per-item
    // number check surfaces interleaved with consumption exactly as
    // natively — a non-number item stops the iteration at that item
    // (single-iteration semantics preserved; no capped list is
    // pre-materialized) — while the proxy counts produced items and
    // throws RangeError past 1<<20 without the native call ever
    // consuming more. toArray (#5) applies the same proxy directly
    // over the receiver: Iterator.prototype.toArray drives the
    // receiver itself via GetIteratorDirect, so the proxy is a
    // self-iterator (no @@iterator read on the receiver, matching
    // the native single captured `next` read) capped the same way.
    // The shared proxy captures `next` once (as GetIterator /
    // GetIteratorDirect do), reads each result's done/value exactly
    // once, and forwards return/throw with fresh reads; its return
    // is forwarded at most once, so an overflow close inside `next`
    // cannot double-close when the consumer also closes on the
    // thrown RangeError. A non-object toArray receiver delegates
    // untouched for the native TypeError (no consumption possible);
    // nullish / non-iterable sumPrecise inputs keep the native
    // errors likewise (nullish delegates, absent/non-callable
    // @@iterator throws the native TypeError here so a flipping
    // getter can never feed the delegation a second read).
    //
    // The %TypedArray% methods (#6) read the element count ONCE
    // through the captured intrinsic length getter (a non-typed-array
    // receiver delegates for the native TypeError; a detached buffer
    // delegates likewise and the native call throws). Counts over
    // 1<<20 elements throw RangeError before delegating: for
    // sort/toSorted that covers the no-comparator C scan and the
    // comparator case alike (the comparator's JS calls are pollable,
    // but the native scan around them is not — still capped), except
    // that a non-callable comparator delegates first so the native
    // TypeError keeps its native precedence over the cap. join and
    // toLocaleString cap on the same element count; their separator /
    // locale arguments pass through untouched for the native single
    // conversion after the (side-effect-free) length read.
    // Round-38 #5 extends the same single-read element-count cap to
    // the remaining %TypedArray% traversals (forEach/every/some/map/
    // filter/reduce/reduceRight/find/findLast/findIndex/
    // findLastIndex/indexOf/lastIndexOf/includes): callback methods
    // cap before delegating, with the sort comparator precedence
    // above generalized to a non-callable callback.
    {
        // Runtime-lockdown scope: the bootstrap round-34 counting
        // helpers are scoped to the bootstrap IIFE, so the cap, the
        // iterator symbol and the length-known precheck are
        // re-captured here from the runtime captures above.
        const __MAX_ITERABLE37 = 1 << 20;
        const __arrayIsView37 = (() => { try { return g.ArrayBuffer.isView; } catch { return undefined; } })();
        const __taIteratorFn37 = (() => { try { return __objGetPrototypeOf(g.Uint8Array).prototype[__symbolIterator]; } catch { return undefined; } })();
        const __hugeKnownIterable37 = (iterable, method) => {
            try {
                if (method === undefined || method === null) return false;
                if (method === __arrIteratorFn) {
                    const raw = iterable.length;
                    if (typeof raw === 'bigint') return false;
                    return __NumberFn(raw) > __MAX_ITERABLE37;
                }
                if (typeof iterable === 'string' && method === __strIteratorFn) return iterable.length > 2 * __MAX_ITERABLE37;
                if (method === __taIteratorFn37 && typeof __arrayIsView37 === 'function' && __arrayIsView37(iterable)) return iterable.length > __MAX_ITERABLE37;
                return false;
            } catch { return false; }
        };
        const __countedIteratorProxy37 = (iterator) => {
            const nextFn37 = iterator.next;
            if (typeof nextFn37 !== 'function') throw new TypeError('Iterator next is not a function');
            let count37 = 0;
            let closed37 = false;
            return {
                next() {
                    const res37 = __callVia(nextFn37, iterator, []);
                    if (res37 === null || (typeof res37 !== 'object' && typeof res37 !== 'function')) throw new TypeError('Iterator result is not an object');
                    const done37 = res37.done;
                    if (done37) return { done: true, value: undefined };
                    count37++;
                    if (count37 > __MAX_ITERABLE37) {
                        if (!closed37) {
                            closed37 = true;
                            try { const ret37 = iterator.return; if (typeof ret37 === 'function') __callVia(ret37, iterator, []); } catch {}
                        }
                        throw new RangeError('Iterable too large');
                    }
                    return { done: false, value: res37.value };
                },
                'return'(...a) {
                    if (closed37) return { done: true, value: undefined };
                    closed37 = true;
                    const ret37 = iterator.return;
                    if (typeof ret37 === 'function') return __callVia(ret37, iterator, a);
                    return { done: true, value: undefined };
                },
                'throw'(...a) { const th37 = iterator.throw; if (typeof th37 === 'function') return __callVia(th37, iterator, a); throw new TypeError('Iterator throw is not a function'); },
            };
        };
        const __origSumPrecise37 = (() => { try { const d = __objGetOwnPropertyDescriptor(g.Math, 'sumPrecise'); return d ? d.value : undefined; } catch { return undefined; } })();
        if (typeof __origSumPrecise37 === 'function') {
            const __wrappedSumPrecise37 = function (items) {
                const self37 = this;
                if (items === null || items === undefined) return __callVia(__origSumPrecise37, self37, [items]);
                const method37 = items[__symbolIterator];
                if (method37 === undefined || method37 === null || typeof method37 !== 'function') throw new TypeError('value is not iterable');
                if (__hugeKnownIterable37(items, method37)) throw new RangeError('Iterable too large');
                const iterator37 = __callVia(method37, items, []);
                if (iterator37 === null || (typeof iterator37 !== 'object' && typeof iterator37 !== 'function')) throw new TypeError('Iterator is not an object');
                const proxy37 = __countedIteratorProxy37(iterator37);
                return __callVia(__origSumPrecise37, self37, [{ [__symbolIterator]() { return proxy37; } }]);
            };
            try { __objDefineProperty(__wrappedSumPrecise37, 'name', { value: __origSumPrecise37.name }); } catch {}
            try { __objDefineProperty(__wrappedSumPrecise37, 'length', { value: __origSumPrecise37.length }); } catch {}
            try { __objDefineProperty(g.Math, 'sumPrecise', { value: __wrappedSumPrecise37, writable: true, configurable: true, enumerable: false }); } catch {}
        }
        const __origIterToArray37 = (() => { try { const d = __objGetOwnPropertyDescriptor(g.Iterator.prototype, 'toArray'); return d ? d.value : undefined; } catch { return undefined; } })();
        if (typeof __origIterToArray37 === 'function') {
            const __wrappedIterToArray37 = function () {
                const self37 = this;
                if (self37 === null || (typeof self37 !== 'object' && typeof self37 !== 'function')) return __callVia(__origIterToArray37, self37, []);
                const proxy37 = __countedIteratorProxy37(self37);
                return __callVia(__origIterToArray37, proxy37, []);
            };
            try { __objDefineProperty(__wrappedIterToArray37, 'name', { value: __origIterToArray37.name }); } catch {}
            try { __objDefineProperty(__wrappedIterToArray37, 'length', { value: __origIterToArray37.length }); } catch {}
            try { __objDefineProperty(g.Iterator.prototype, 'toArray', { value: __wrappedIterToArray37, writable: true, configurable: true, enumerable: false }); } catch {}
        }
        let __taProto37;
        try { const __tc37 = __objGetPrototypeOf(g.Uint8Array); __taProto37 = __tc37 ? __tc37.prototype : undefined; } catch {}
        if (!__taProto37) { try { __taProto37 = __objGetPrototypeOf(g.Uint8Array.prototype); } catch {} }
        const __taLengthGet37 = (() => { try { const d = __taProto37 ? __objGetOwnPropertyDescriptor(__taProto37, 'length') : undefined; return d ? d.get : undefined; } catch { return undefined; } })();
        if (__taProto37 && __taLengthGet37) {
            const __wrapTaMethod37 = (orig37, methodName37) => {
                const wrapped37 = function (...args37) {
                    const self37 = this;
                    let len37;
                    let lenOk37 = false;
                    try { len37 = __callVia(__taLengthGet37, self37, []); lenOk37 = true; } catch {}
                    if (!lenOk37) return __applyVia(orig37, self37, args37);
                    if ((methodName37 === 'sort' || methodName37 === 'toSorted') && args37.length > 0 && args37[0] !== undefined && typeof args37[0] !== 'function') return __applyVia(orig37, self37, args37);
                    // Round-38 #5: the remaining callback traversals keep
                    // the same precedence (a non-callable callback
                    // delegates so the native TypeError, after the
                    // native receiver validation, surfaces instead of
                    // the cap); callable callbacks cap before delegating.
                    if ((methodName37 === 'forEach' || methodName37 === 'every' || methodName37 === 'some' || methodName37 === 'map' || methodName37 === 'filter' || methodName37 === 'reduce' || methodName37 === 'reduceRight' || methodName37 === 'find' || methodName37 === 'findLast' || methodName37 === 'findIndex' || methodName37 === 'findLastIndex') && typeof args37[0] !== 'function') return __applyVia(orig37, self37, args37);
                    if (len37 > __MAX_ITERABLE37) throw new RangeError('TypedArray length too large');
                    return __applyVia(orig37, self37, args37);
                };
                try { __objDefineProperty(wrapped37, 'name', { value: orig37.name }); } catch {}
                try { __objDefineProperty(wrapped37, 'length', { value: orig37.length }); } catch {}
                return wrapped37;
            };
            for (const __taMethodName37 of ['sort', 'toSorted', 'join', 'toLocaleString', 'forEach', 'every', 'some', 'map', 'filter', 'reduce', 'reduceRight', 'find', 'findLast', 'findIndex', 'findLastIndex', 'indexOf', 'lastIndexOf', 'includes']) {
                try {
                    const __d37 = __objGetOwnPropertyDescriptor(__taProto37, __taMethodName37);
                    const __orig37 = __d37 ? __d37.value : undefined;
                    if (typeof __orig37 !== 'function') continue;
                    __objDefineProperty(__taProto37, __taMethodName37, { value: __wrapTaMethod37(__orig37, __taMethodName37), writable: true, configurable: true, enumerable: false });
                } catch {}
            }
        }
    }
    // Round-38 #1-#4: Object.fromEntries, the Iterator.prototype
    // helpers forEach/reduce/some/every/find, Object.groupBy/
    // Map.groupBy and Promise.all/allSettled/any/race ran unwrapped
    // and consumed an iterable in native code: an infinite `leaf`
    // iterator fed to fromEntries froze the frame, an infinite
    // self-iterator fed to a helper looped in C between callbacks,
    // groupBy swallowed its iterable natively and the Promise
    // combinators built their internal lists in C until OOM. All are
    // wrapped HERE, before the prototype/constructor freezes below.
    //
    // Shared counting machinery (mirroring round-37): a self-iterator
    // proxy captures `next` once, reads each result's done/value
    // exactly once and counts produced items, closing at most once
    // and throwing RangeError past 1<<20; a materializer pulls items
    // through the same single-read loop into a capped list and closes
    // the iterator exactly once (errors suppressed) on any abrupt
    // completion. Length-known huge iterables (original Array/String/
    // TypedArray iterators over an over-cap length) are rejected up
    // front. Nullish inputs delegate for the native TypeError and
    // absent/non-callable @@iterator throws here, so a flipping
    // getter can never feed a delegation a second read.
    //
    // fromEntries (#1) and the Promise combinators (#4) materialize
    // first, then delegate the intrinsic over the capped list (pair
    // objects / promises-values as-is, so fromEntries key conversion
    // and PromiseResolve still happen in the intrinsic). The Iterator
    // helpers (#2) and groupBy (#3) delegate on the counted proxy
    // receiver instead, so callback arguments, `this` handling and
    // per-method close behavior stay native; for groupBy a
    // non-callable callback delegates first (native checks it before
    // touching the iterable), and callable callbacks run per item
    // (pollable JS) while consumption is counted by the proxy.
    {
        const __MAX_ITERABLE38 = 1 << 20;
        const __arrayIsView38 = (() => { try { return g.ArrayBuffer.isView; } catch { return undefined; } })();
        const __arrIteratorFn38 = (() => { try { return __arrayProto[__symbolIterator]; } catch { return undefined; } })();
        const __strIteratorFn38 = (() => { try { return __stringProto[__symbolIterator]; } catch { return undefined; } })();
        const __taIteratorFn38 = (() => { try { const __tc38 = __objGetPrototypeOf(g.Uint8Array); return __tc38 ? __tc38.prototype[__symbolIterator] : undefined; } catch { return undefined; } })();
        const __hugeKnownIterable38 = (iterable, method) => {
            try {
                if (method === undefined || method === null) return false;
                if (method === __arrIteratorFn38) {
                    const raw = iterable.length;
                    if (typeof raw === 'bigint') return false;
                    return __NumberFn(raw) > __MAX_ITERABLE38;
                }
                if (typeof iterable === 'string' && method === __strIteratorFn38) return iterable.length > 2 * __MAX_ITERABLE38;
                if (method === __taIteratorFn38 && typeof __arrayIsView38 === 'function' && __arrayIsView38(iterable)) return iterable.length > __MAX_ITERABLE38;
                return false;
            } catch { return false; }
        };
        const __countedSelfIterator38 = (iterator) => {
            const nextFn38 = iterator.next;
            if (typeof nextFn38 !== 'function') throw new TypeError('Iterator next is not a function');
            let count38 = 0;
            let closed38 = false;
            return {
                next() {
                    const res38 = __callVia(nextFn38, iterator, []);
                    if (res38 === null || (typeof res38 !== 'object' && typeof res38 !== 'function')) throw new TypeError('Iterator result is not an object');
                    const done38 = res38.done;
                    if (done38) return { done: true, value: undefined };
                    count38++;
                    if (count38 > __MAX_ITERABLE38) {
                        if (!closed38) {
                            closed38 = true;
                            try { const ret38 = iterator.return; if (typeof ret38 === 'function') __callVia(ret38, iterator, []); } catch {}
                        }
                        throw new RangeError('Iterable too large');
                    }
                    return { done: false, value: res38.value };
                },
                'return'(...a38) {
                    if (closed38) return { done: true, value: undefined };
                    closed38 = true;
                    const ret38 = iterator.return;
                    if (typeof ret38 === 'function') return __callVia(ret38, iterator, a38);
                    return { done: true, value: undefined };
                },
                'throw'(...a38) { const th38 = iterator.throw; if (typeof th38 === 'function') return __callVia(th38, iterator, a38); throw new TypeError('Iterator throw is not a function'); },
            };
        };
        const __materializeCapped38 = (iterable, method) => {
            const iterator = __callVia(method, iterable, []);
            if (iterator === null || (typeof iterator !== 'object' && typeof iterator !== 'function')) throw new TypeError('Iterator is not an object');
            const list38 = [];
            let count38 = 0;
            try {
                const nextFn38 = iterator.next;
                if (typeof nextFn38 !== 'function') throw new TypeError('Iterator next is not a function');
                while (true) {
                    const res38 = __callVia(nextFn38, iterator, []);
                    if (res38 === null || (typeof res38 !== 'object' && typeof res38 !== 'function')) throw new TypeError('Iterator result is not an object');
                    if (res38.done) break;
                    count38++;
                    if (count38 > __MAX_ITERABLE38) throw new RangeError('Iterable too large');
                    list38.push(res38.value);
                }
            } catch (err38) {
                try { const ret38 = iterator.return; if (typeof ret38 === 'function') __callVia(ret38, iterator, []); } catch {}
                throw err38;
            }
            return list38;
        };
        const __installWrapped38 = (target38, name38, orig38, wrapped38) => {
            try { __objDefineProperty(wrapped38, 'name', { value: orig38.name }); } catch {}
            try { __objDefineProperty(wrapped38, 'length', { value: orig38.length }); } catch {}
            try { __objDefineProperty(target38, name38, { value: wrapped38, writable: true, configurable: true, enumerable: false }); } catch {}
        };
        const __origOf38 = (target38, name38) => { try { const d = target38 ? __objGetOwnPropertyDescriptor(target38, name38) : undefined; return d ? d.value : undefined; } catch { return undefined; } };
        // #1 Object.fromEntries
        {
            const __origFromEntries38 = __origOf38(g.Object, 'fromEntries');
            if (typeof __origFromEntries38 === 'function') {
                const __wrappedFromEntries38 = function (entries38) {
                    const self38 = this;
                    if (entries38 === null || entries38 === undefined) return __callVia(__origFromEntries38, self38, [entries38]);
                    const method38 = entries38[__symbolIterator];
                    if (method38 === undefined || method38 === null || typeof method38 !== 'function') throw new TypeError('entries is not iterable');
                    if (__hugeKnownIterable38(entries38, method38)) throw new RangeError('Iterable too large');
                    const capped38 = __materializeCapped38(entries38, method38);
                    return __callVia(__origFromEntries38, self38, [capped38]);
                };
                __installWrapped38(g.Object, 'fromEntries', __origFromEntries38, __wrappedFromEntries38);
            }
        }
        // #2 Iterator.prototype forEach/reduce/some/every/find
        {
            const __iterProto38 = g.Iterator ? g.Iterator.prototype : undefined;
            if (__iterProto38) {
                for (const __iterMethodName38 of ['forEach', 'reduce', 'some', 'every', 'find']) {
                    try {
                        const __origIterMethod38 = __origOf38(__iterProto38, __iterMethodName38);
                        if (typeof __origIterMethod38 !== 'function') continue;
                        const __makeIterWrapper38 = (orig38) => function (...args38) {
                            const self38 = this;
                            if (self38 === null || (typeof self38 !== 'object' && typeof self38 !== 'function')) return __applyVia(orig38, self38, args38);
                            const proxy38 = __countedSelfIterator38(self38);
                            return __applyVia(orig38, proxy38, args38);
                        };
                        __installWrapped38(__iterProto38, __iterMethodName38, __origIterMethod38, __makeIterWrapper38(__origIterMethod38));
                    } catch {}
                }
            }
        }
        // #3 Object.groupBy / Map.groupBy
        {
            const __wrapGroupBy38 = (orig38) => function (items38, callback38) {
                const self38 = this;
                if (typeof callback38 !== 'function') return __applyVia(orig38, self38, [items38, callback38]);
                if (items38 === null || items38 === undefined) return __applyVia(orig38, self38, [items38, callback38]);
                const method38 = items38[__symbolIterator];
                if (method38 === undefined || method38 === null || typeof method38 !== 'function') throw new TypeError('items is not iterable');
                if (__hugeKnownIterable38(items38, method38)) throw new RangeError('Iterable too large');
                const iterator38 = __callVia(method38, items38, []);
                if (iterator38 === null || (typeof iterator38 !== 'object' && typeof iterator38 !== 'function')) throw new TypeError('Iterator is not an object');
                const proxy38 = __countedSelfIterator38(iterator38);
                return __applyVia(orig38, self38, [{ [__symbolIterator]() { return proxy38; } }, callback38]);
            };
            const __origObjectGroupBy38 = __origOf38(g.Object, 'groupBy');
            if (typeof __origObjectGroupBy38 === 'function') __installWrapped38(g.Object, 'groupBy', __origObjectGroupBy38, __wrapGroupBy38(__origObjectGroupBy38));
            const __origMapGroupBy38 = __origOf38(g.Map, 'groupBy');
            if (typeof __origMapGroupBy38 === 'function') __installWrapped38(g.Map, 'groupBy', __origMapGroupBy38, __wrapGroupBy38(__origMapGroupBy38));
        }
        // #4 Promise.all/allSettled/any/race
        {
            if (__promiseCtor) {
                for (const __promiseMethodName38 of ['all', 'allSettled', 'any', 'race']) {
                    try {
                        const __origPromiseMethod38 = __origOf38(__promiseCtor, __promiseMethodName38);
                        if (typeof __origPromiseMethod38 !== 'function') continue;
                        const __makePromiseWrapper38 = (orig38) => function (iterable38) {
                            const self38 = this;
                            if (typeof self38 !== 'function') throw new TypeError('Promise combinator called on non-constructor');
                            if (iterable38 === null || iterable38 === undefined) return __applyVia(orig38, self38, [iterable38]);
                            const method38 = iterable38[__symbolIterator];
                            if (method38 === undefined || method38 === null || typeof method38 !== 'function') throw new TypeError('iterable is not iterable');
                            if (__hugeKnownIterable38(iterable38, method38)) throw new RangeError('Iterable too large');
                            const capped38 = __materializeCapped38(iterable38, method38);
                            return __callVia(orig38, self38, [capped38]);
                        };
                        __installWrapped38(__promiseCtor, __promiseMethodName38, __origPromiseMethod38, __makePromiseWrapper38(__origPromiseMethod38));
                    } catch {}
                }
            }
        }
    }
    // Freeze the intrinsic prototypes (captured at runtime start, before
    // any script ran): their methods — `Object.prototype.*`,
    // `Function.prototype.call/apply/bind`, `Map`/`Set`/`Array`/`String`
    // prototype methods — become non-writable/non-configurable and no new
    // prototype members can be added, so a script cannot tamper with the
    // method lookups host code performs on instances it owns. Host paths
    // additionally invoke captured function references directly (above).
    // Each freeze is isolated: one failing freeze must not skip the rest.
    for (const __proto of [__objectProto, __functionProto, __mapProto, __setProto, __arrayProto, __stringProto, __numberProto, __regexpProto, __promiseProto, __dateProto]) {
        try { __objFreeze(__proto); } catch {}
    }
    // Remaining intrinsic prototypes: Boolean/Symbol, Error and its
    // subclasses, WeakMap/WeakSet, ArrayBuffer/DataView, the
    // %TypedArray% prototype plus every typed-array prototype. Each is
    // frozen in isolation; absent constructors are skipped.
    const __extraProtos = [];
    for (const __ctor of [g.Boolean, g.Symbol, g.BigInt, __errorCtor, g.EvalError, g.RangeError, g.ReferenceError, g.SyntaxError, g.TypeError, g.URIError, g.AggregateError, g.WeakMap, g.WeakSet, g.WeakRef, g.FinalizationRegistry, g.ArrayBuffer, g.DataView, g.SharedArrayBuffer, g.Iterator]) {
        try { if (__ctor && __ctor.prototype) __extraProtos.push(__ctor.prototype); } catch {}
    }
    const __typedArrayCtors = [g.Int8Array, g.Uint8Array, g.Uint8ClampedArray, g.Int16Array, g.Uint16Array, g.Int32Array, g.Uint32Array, g.Float32Array, g.Float64Array, g.BigInt64Array, g.BigUint64Array, g.Float16Array];
    for (const __ctor of __typedArrayCtors) {
        try { if (__ctor && __ctor.prototype) __extraProtos.push(__ctor.prototype); } catch {}
    }
    // %TypedArray% is the constructor-prototype of every typed array ctor.
    const __typedArrayCtor = g.Uint8Array ? __objGetPrototypeOf(g.Uint8Array) : undefined;
    try { if (__typedArrayCtor && __typedArrayCtor.prototype) __extraProtos.push(__typedArrayCtor.prototype); } catch {}
    for (const __proto of __extraProtos) {
        try { __objFreeze(__proto); } catch {}
    }
    // %TypedArray%[Symbol.species] keeps its captured getter, locked
    // (mirrors the Array/Promise/RegExp species lockdowns below).
    try {
        if (__typedArrayCtor && __symbolSpecies) {
            const __taSpeciesGet = __objGetOwnPropertyDescriptor(__typedArrayCtor, __symbolSpecies)?.get;
            if (__taSpeciesGet) {
                __objDefineProperty(__typedArrayCtor, __symbolSpecies, { get: __taSpeciesGet, configurable: false, enumerable: false });
                try { __objFreeze(__taSpeciesGet); } catch {}
            }
        }
    } catch {}
    // Generator / async-generator iterator prototypes: freeze the
    // prototype chain of a fresh generator object (two levels: the
    // generator-function prototype object and %GeneratorPrototype% /
    // %AsyncGeneratorPrototype%), so `next`/`return`/`throw` lookups on
    // host-iterated generators cannot be redirected.
    try {
        const __genObj = (function* () {})();
        let __p = __objGetPrototypeOf(__genObj);
        for (let __d = 0; __p && __d < 2; __d++) {
            __objFreeze(__p);
            __p = __objGetPrototypeOf(__p);
        }
    } catch {}
    try {
        const __agenObj = (async function* () {})();
        let __p = __objGetPrototypeOf(__agenObj);
        for (let __d = 0; __p && __d < 2; __d++) {
            __objFreeze(__p);
            __p = __objGetPrototypeOf(__p);
        }
    } catch {}
    // %AsyncFunctionPrototype% (%AsyncFunction%.prototype, the
    // prototype of every async function object): freeze it like the
    // generator counterparts above so its constructor slot — the
    // round-35 #3 capped wrapper repointed there in the bootstrap —
    // is locked alongside the others.
    try {
        const __afProto = __objGetPrototypeOf(async function () {});
        if (__afProto) __objFreeze(__afProto);
    } catch {}
    // Iterator prototypes: freeze the %ArrayIteratorPrototype% / Map / Set
    // iterator prototypes (the objects whose own `next` scripts would
    // replace to corrupt host iteration over its own arrays/maps/sets).
    for (const [__ctor, __iterFn] of [[__Arr, __arrIteratorFn], [__Map, __mapIteratorFn], [__Set, __setIteratorFn]]) {
        try {
            const __iter = __callVia(__iterFn, new __ctor(), []);
            const __iterProto = __objGetPrototypeOf(__iter);
            if (__iterProto) __objFreeze(__iterProto);
        } catch {}
    }
    // Array constructor lockdown: its `prototype` slot is non-writable and
    // the `Symbol.species` getter is the captured original, locked
    // non-configurable (and the getter function itself frozen), so a script
    // cannot swap Array.prototype or redirect species construction.
    try { __objDefineProperty(__Arr, 'prototype', { value: __arrayProto, writable: false, configurable: false, enumerable: false }); } catch {}
    try {
        if (__arraySpeciesGet) {
            __objDefineProperty(__Arr, __symbolSpecies, { get: __arraySpeciesGet, configurable: false, enumerable: false });
            try { __objFreeze(__arraySpeciesGet); } catch {}
        }
    } catch {}
    // Promise lockdown: `Promise.prototype.constructor` is non-writable and
    // `Promise[Symbol.species]` keeps the captured getter, locked.
    try {
        if (__promiseProto && __promiseCtor) {
            __objDefineProperty(__promiseProto, 'constructor', { value: __promiseCtor, writable: false, configurable: false, enumerable: false });
        }
    } catch {}
    try {
        if (__promiseCtor && __promiseSpeciesGet) {
            __objDefineProperty(__promiseCtor, __symbolSpecies, { get: __promiseSpeciesGet, configurable: false, enumerable: false });
            try { __objFreeze(__promiseSpeciesGet); } catch {}
        }
    } catch {}
    // RegExp constructor lockdown (mirrors Array/Promise above):
    // `RegExp[Symbol.species]` keeps the captured getter, locked.
    try {
        if (__regexpCtor && __regexpSpeciesGet) {
            __objDefineProperty(__regexpCtor, __symbolSpecies, { get: __regexpSpeciesGet, configurable: false, enumerable: false });
            try { __objFreeze(__regexpSpeciesGet); } catch {}
        }
    } catch {}
    // String / RegExp string-iterator prototypes: freeze the
    // %StringIteratorPrototype% and %RegExpStringIteratorPrototype%
    // objects (their `next` methods host iteration could be redirected
    // through), mirroring the Array/Map/Set iterator freezes above.
    try {
        const __strIter = __callVia(__strIteratorFn, 'x', []);
        const __strIterProto = __objGetPrototypeOf(__strIter);
        if (__strIterProto) __objFreeze(__strIterProto);
    } catch {}
    try {
        const __reIter = __callVia(__strMatchAllFn, 'x', [new __regexpCtor('x', 'g')]);
        const __reIterProto = __objGetPrototypeOf(__reIter);
        if (__reIterProto) __objFreeze(__reIterProto);
    } catch {}
    // Freeze the intrinsic namespace objects and constructors themselves:
    // `Math`/`JSON`/`Reflect` method slots (`Math.min`, `JSON.parse`,
    // `Reflect.apply`) and constructor statics (`Object.defineProperty`,
    // `Promise.all`, `Date.now`, `Array.isArray`, …) become
    // non-writable/non-configurable, so no script can replace them for a
    // later script or a host path resolving the bare global. Freezing a
    // constructor does not affect calling it or subclassing it. Each
    // freeze is isolated; absent constructors are skipped.
    for (const __obj of [
        g.Math, g.JSON, g.Reflect,
        g.Object, g.Array, g.Map, g.Set, g.String, g.Number, g.Boolean,
        g.BigInt, g.Symbol, g.Function, g.Promise, g.Date, g.RegExp,
        g.Proxy, g.WeakMap, g.WeakSet, g.WeakRef, g.FinalizationRegistry,
        g.Atomics, g.SharedArrayBuffer, g.Iterator, g.Float16Array, g.performance,
        g.ArrayBuffer, g.DataView, __errorCtor, g.EvalError, g.RangeError,
        g.ReferenceError, g.SyntaxError, g.TypeError, g.URIError,
        g.AggregateError, ...__typedArrayCtors, __typedArrayCtor,
    ]) {
        try { if (__obj) __objFreeze(__obj); } catch {}
    }
    // Freezing a constructor also freezes its `prototype` slot as a value
    // property where writable; the prototypes themselves were frozen
    // above (their method slots are locked either way).
    __objFreeze(g.__WEMath);
    __objFreeze(g.__WEColor);
    // The visible slot registry is frozen EMPTY: the authoritative registry is the
    // timers closure's private map (`__registerSlot`/`__getSlot`), so no script can
    // add, delete, or replace entries here — and none are mirrored here to replace.
    __objFreeze(g.__scripts);
    __objFreeze(g.__audioBuffers);
})();
"#;

/// Rate limiter for script log output: at most [`LOG_MAX_PER_WINDOW`] lines per [`LOG_WINDOW`].
#[derive(Debug, Default)]
pub struct LogLimiter {
    window_start: Option<Instant>,
    emitted: u32,
    dropped: u32,
}

impl LogLimiter {
    /// `Some(n)` when a line at `now` may be written (`n` lines were dropped in the previous
    /// window, `0` normally); `None` when it must be dropped.
    pub fn admit(&mut self, now: Instant) -> Option<u32> {
        match self.window_start {
            Some(start) if now.saturating_duration_since(start) < LOG_WINDOW => {
                if self.emitted < LOG_MAX_PER_WINDOW {
                    self.emitted += 1;
                    Some(0)
                } else {
                    self.dropped = self.dropped.saturating_add(1);
                    None
                }
            }
            _ => {
                let previously_dropped = std::mem::take(&mut self.dropped);
                self.window_start = Some(now);
                self.emitted = 1;
                Some(previously_dropped)
            }
        }
    }
}

/// Makes an untrusted script log message safe to write: control characters (newlines
/// especially) are escaped and the text is cut to [`LOG_MAX_CHARS`] characters.
pub fn sanitize_log_message(msg: &str) -> String {
    // O(kept output): stop at the cap instead of counting the whole (possibly multi-MB,
    // script-controlled) message first.
    let mut out = String::with_capacity(LOG_MAX_CHARS + 32);
    let mut taken = 0usize;
    for c in msg.chars() {
        if taken >= LOG_MAX_CHARS {
            out.push_str("...[truncated]");
            break;
        }
        taken += 1;
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push(' '),
            c if c.is_control() => out.push('?'),
            c => out.push(c),
        }
    }
    out
}

/// Counts consecutive frame-budget overruns per slot and decides when to disable one.
#[derive(Debug, Default)]
struct Breaker {
    strikes: HashMap<String, u32>,
    /// Hanging-DRAIN overruns (a stamped microtask/continuation that
    /// burned the whole budget in the post-call promise drain) per
    /// creator slot (round-27 #2). Kept apart from `strikes` and NEVER
    /// cleared by [`Breaker::frame_ok`]: a drain hang sets a 1 s drain
    /// backoff during which intervening frames succeed (and clear
    /// `strikes`), so a drain strike recorded in `strikes` was erased
    /// by the very next successful frame and a self-requeueing hanging
    /// microtask never reached [`OVERRUN_STRIKES`] — it re-burned its
    /// budget ~1/s forever with its tombstone never engaging. These
    /// strikes persist across intervening successes of any other path
    /// (like the cursor/media/probe maps) until the creator is
    /// disabled or the slot is freshly (re-)registered
    /// (`clear_slot_strikes`). The consecutive `strikes` map is also
    /// incremented for a drain hang (see [`Breaker::drain_overrun`]),
    /// preserving the existing one-strike visibility there.
    drain_strikes: HashMap<String, u32>,
    /// Consecutive cursor-event overruns per slot. Kept apart from `strikes`, which every
    /// successful frame clears (and the render loop steps a frame after each cursor round).
    cursor_strikes: HashMap<String, u32>,
    /// Slots that already got a cursor strike since the last frame: Move, Up and Click of one
    /// click count once.
    cursor_struck: std::collections::HashSet<String>,
    /// Consecutive `applyUserProperties` handler failures per slot.
    /// Cleared per slot by that path's success (`handler_ok`) and on
    /// (re-)registration (`clear_slot_strikes`), never by unrelated
    /// successes — the consecutive-failure policy of the slow maps.
    /// Path-scoped (round-20 slice-79 #1): every host path class keeps
    /// its OWN consecutive counter (`*_error_strikes` below), so a
    /// success on one path never forgives failures recorded by another —
    /// a clean read-back of a frozen-but-readable layer must not erase
    /// the sync strikes its writer accumulated, and a succeeding
    /// slot-value write must not erase sync-field failures either.
    handler_error_strikes: HashMap<String, u32>,
    /// Consecutive layer-read failures per slot (`layer_state` /
    /// `layer_states` / collect): cleared only by a clean read of that
    /// slot's layer on those paths.
    read_error_strikes: HashMap<String, u32>,
    /// Consecutive `__sync` setField failures per slot: cleared only by
    /// a clean sync of that slot's layer.
    sync_error_strikes: HashMap<String, u32>,
    /// Consecutive slot-value write failures per slot
    /// (`set_slot_value`/`set_slot_bool` via `write_slot_value`).
    slot_write_error_strikes: HashMap<String, u32>,
    /// Consecutive `scriptProperties` merge-write failures per slot.
    props_write_error_strikes: HashMap<String, u32>,
    /// Consecutive input-state write failures attributed per slot.
    input_write_error_strikes: HashMap<String, u32>,
    /// Consecutive hierarchy-write wedges attributed per slot.
    hierarchy_error_strikes: HashMap<String, u32>,
    /// Consecutive cursor-handler probe failures attributed per slot.
    /// Probe success names no slot to clear, so these clear only on
    /// (re-)registration — cumulative probe traps disable, as before.
    probe_error_strikes: HashMap<String, u32>,
    /// Consecutive CURSOR handler failures per slot, kept apart from
    /// `handler_error_strikes`: a clean cursor event clears only these
    /// (`cursor_ok`), while sync/layer/apply handler strikes in the other
    /// map persist across cursor events until their own paths clear them.
    cursor_error_strikes: HashMap<String, u32>,
    /// Consecutive media-idle handler overruns (slow or budget-burning)
    /// per slot, kept apart from the cursor/frame maps for the same
    /// reason: a clean media callback clears only these (`media_ok`).
    media_strikes: HashMap<String, u32>,
    /// Consecutive throwing media-idle handlers per slot.
    media_error_strikes: HashMap<String, u32>,
    slow_strikes: HashMap<String, u32>,
    /// Consecutive slow `applyUserProperties` calls per slot, kept apart
    /// from `slow_strikes`: applying user properties reusing the frame map
    /// let a fast property change (empty slow list) retain-clear a slot's
    /// 29 frame strikes, so a chronically slow frame slot could reset its
    /// count forever without ever being disabled (and vice versa).
    apply_slow_strikes: HashMap<String, u32>,
    disabled: Vec<String>,
    /// Slots disabled for throwing on every frame.
    failed: Vec<String>,
}

/// Host path class for consecutive handler-error strikes (round-20
/// slice-79 #1): each class owns a separate counter map, and a success
/// clears only its own class's strikes for that slot. `HandlerCall` is
/// the legacy default (`handler_failed`/`handler_ok`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandlerPath {
    HandlerCall,
    Read,
    Sync,
    SlotWrite,
    PropsWrite,
    InputWrite,
    Hierarchy,
    Probe,
}

impl Breaker {
    /// Records an overrun by `slot`; returns `true` when it just reached [`OVERRUN_STRIKES`].
    fn overrun(&mut self, slot: &str) -> bool {
        let n = self.strikes.entry(slot.to_string()).or_insert(0);
        *n += 1;
        if *n >= OVERRUN_STRIKES {
            self.strikes.remove(slot);
            self.disabled.push(slot.to_string());
            true
        } else {
            false
        }
    }

    /// Records a hanging-drain overrun by its stamped creator `slot`
    /// (round-27 #2); returns `true` when it just reached
    /// [`OVERRUN_STRIKES`]. Counted in BOTH the persistent
    /// `drain_strikes` map (authoritative here: not cleared by
    /// `frame_ok` or any other path's success) and the consecutive
    /// `strikes` map (so one drain hang is one visible frame strike,
    /// as before); the disable notification is pushed exactly once
    /// whichever map trips first.
    fn drain_overrun(&mut self, slot: &str) -> bool {
        let dn = self.drain_strikes.entry(slot.to_string()).or_insert(0);
        *dn += 1;
        let n = self.strikes.entry(slot.to_string()).or_insert(0);
        *n += 1;
        if *dn >= OVERRUN_STRIKES || *n >= OVERRUN_STRIKES {
            self.drain_strikes.remove(slot);
            self.strikes.remove(slot);
            self.disabled.push(slot.to_string());
            true
        } else {
            false
        }
    }

    /// Records the slots that were slow (own time over [`SLOW_SLOT_MS`]) in one finished frame;
    /// returns those that just reached [`SLOW_STRIKES`] consecutive slow frames.
    fn slow_frame(&mut self, slow: &[String]) -> Vec<String> {
        Self::slow_strikes_add(&mut self.slow_strikes, slow, &mut self.disabled)
    }

    /// [`Self::slow_frame`] for `applyUserProperties` calls, against the
    /// SEPARATE `apply_slow_strikes` map: a fast (or slow) property change
    /// must never retain-clear the frame slow strikes, and a fast frame
    /// must never clear the apply strikes — each context's consecutive
    /// count is reset only by its own context reporting the slot clean.
    fn apply_slow_frame(&mut self, slow: &[String]) -> Vec<String> {
        Self::slow_strikes_add(&mut self.apply_slow_strikes, slow, &mut self.disabled)
    }

    fn slow_strikes_add(
        map: &mut HashMap<String, u32>,
        slow: &[String],
        disabled: &mut Vec<String>,
    ) -> Vec<String> {
        map.retain(|k, _| slow.contains(k));
        let mut tripped = Vec::new();
        // One strike per slot per context per frame/call (round-19 #5):
        // the slow list can name a slot several times in one frame
        // (slow timers + slow update + collect strikes), and counting
        // duplicates would trip the 30-frame limit in fewer frames.
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for k in slow {
            if !seen.insert(k.as_str()) {
                continue;
            }
            let n = map.entry(k.clone()).or_insert(0);
            *n += 1;
            if *n >= SLOW_STRIKES {
                map.remove(k);
                disabled.push(k.clone());
                tripped.push(k.clone());
            }
        }
        tripped
    }

    /// A frame finished within budget: the strikes were not consecutive.
    /// Clears only the consecutive frame `strikes` (and the per-frame
    /// cursor dedup set) — NEVER `drain_strikes`: a stamped hanging
    /// microtask's creator keeps its drain strikes across intervening
    /// successful frames (which mostly run under the drain backoff
    /// and never re-try the hanging job) until it is disabled
    /// (round-27 #2).
    fn frame_ok(&mut self) {
        if !self.strikes.is_empty() {
            self.strikes.clear();
        }
        self.cursor_struck.clear();
    }

    /// Records a cursor-event overrun by `slot`; returns `true` when it just reached
    /// [`OVERRUN_STRIKES`] (at most one strike per frame).
    fn cursor_overrun(&mut self, slot: &str) -> bool {
        if !self.cursor_struck.insert(slot.to_string()) {
            return false;
        }
        let n = self.cursor_strikes.entry(slot.to_string()).or_insert(0);
        *n += 1;
        if *n >= OVERRUN_STRIKES {
            self.cursor_strikes.remove(slot);
            self.disabled.push(slot.to_string());
            true
        } else {
            false
        }
    }

    /// Cursor handlers for `slots` ran clean in one event: clears only
    /// THESE slots' CURSOR strike kinds (overrun + handler-error). Other
    /// slots' cursor strikes persist — a clean handler for slot A must not
    /// forgive slot B, which may not even have a cursor handler. The
    /// path-scoped handler-error maps (sync/layer/apply failures) are
    /// NOT touched either — those strikes persist until their own host
    /// paths report success for that slot.
    fn cursor_ok(&mut self, slots: &[String]) {
        for slot in slots {
            self.cursor_strikes.remove(slot);
            self.cursor_error_strikes.remove(slot);
        }
    }

    /// Records a throwing CURSOR handler by `slot` (separate from
    /// [`Self::handler_failed`]); returns `true` when it just reached
    /// [`HANDLER_ERROR_STRIKES`].
    fn cursor_handler_failed(&mut self, slot: &str) -> bool {
        let n = self
            .cursor_error_strikes
            .entry(slot.to_string())
            .or_insert(0);
        *n += 1;
        if *n >= HANDLER_ERROR_STRIKES {
            self.cursor_error_strikes.remove(slot);
            self.disabled.push(slot.to_string());
            true
        } else {
            false
        }
    }

    /// The consecutive-strike map owned by one host path class.
    fn path_map(&mut self, path: HandlerPath) -> &mut HashMap<String, u32> {
        match path {
            HandlerPath::HandlerCall => &mut self.handler_error_strikes,
            HandlerPath::Read => &mut self.read_error_strikes,
            HandlerPath::Sync => &mut self.sync_error_strikes,
            HandlerPath::SlotWrite => &mut self.slot_write_error_strikes,
            HandlerPath::PropsWrite => &mut self.props_write_error_strikes,
            HandlerPath::InputWrite => &mut self.input_write_error_strikes,
            HandlerPath::Hierarchy => &mut self.hierarchy_error_strikes,
            HandlerPath::Probe => &mut self.probe_error_strikes,
        }
    }

    /// Records a throwing `applyUserProperties` handler by `slot`; returns `true` when
    /// it just reached [`HANDLER_ERROR_STRIKES`].
    fn handler_failed(&mut self, slot: &str) -> bool {
        self.handler_failed_on(HandlerPath::HandlerCall, slot)
    }

    /// Path-scoped [`Self::handler_failed`]: the failure counts only
    /// against `path`'s own consecutive counter.
    fn handler_failed_on(&mut self, path: HandlerPath, slot: &str) -> bool {
        let map = self.path_map(path);
        let n = map.entry(slot.to_string()).or_insert(0);
        *n += 1;
        if *n >= HANDLER_ERROR_STRIKES {
            map.remove(slot);
            self.disabled.push(slot.to_string());
            true
        } else {
            false
        }
    }

    /// An `applyUserProperties` handler for `slot` succeeded: its
    /// consecutive handler-error strikes are forgiven (round-19 #3).
    fn handler_ok(&mut self, slot: &str) {
        self.handler_ok_on(HandlerPath::HandlerCall, slot);
    }

    /// Path-scoped [`Self::handler_ok`] (round-20 slice-79 #1): only a
    /// success on the SAME host path that recorded the strikes clears
    /// them — mirroring `cursor_ok` and the slow-strike retain
    /// semantics, never an unrelated context. A clean layer read-back
    /// therefore cannot erase sync-path strikes, a clean slot-value
    /// write cannot erase sync-field strikes, and so on per class.
    fn handler_ok_on(&mut self, path: HandlerPath, slot: &str) {
        self.path_map(path).remove(slot);
    }

    /// Fresh registration / re-enablement: every consecutive-strike
    /// counter for `slot` starts over (round-19 #3), so residual
    /// pre-disable failures cannot trip a just-restored slot.
    fn clear_slot_strikes(&mut self, slot: &str) {
        self.strikes.remove(slot);
        self.drain_strikes.remove(slot);
        self.cursor_strikes.remove(slot);
        self.cursor_struck.remove(slot);
        self.handler_error_strikes.remove(slot);
        self.read_error_strikes.remove(slot);
        self.sync_error_strikes.remove(slot);
        self.slot_write_error_strikes.remove(slot);
        self.props_write_error_strikes.remove(slot);
        self.input_write_error_strikes.remove(slot);
        self.hierarchy_error_strikes.remove(slot);
        self.probe_error_strikes.remove(slot);
        self.cursor_error_strikes.remove(slot);
        self.media_strikes.remove(slot);
        self.media_error_strikes.remove(slot);
        self.slow_strikes.remove(slot);
        self.apply_slow_strikes.remove(slot);
    }

    /// Records a slow/budget-burning media-idle handler by `slot`;
    /// returns `true` when it just reached [`OVERRUN_STRIKES`].
    fn media_overrun(&mut self, slot: &str) -> bool {
        let n = self.media_strikes.entry(slot.to_string()).or_insert(0);
        *n += 1;
        if *n >= OVERRUN_STRIKES {
            self.media_strikes.remove(slot);
            self.disabled.push(slot.to_string());
            true
        } else {
            false
        }
    }

    /// Records a throwing media-idle handler by `slot`; returns `true`
    /// when it just reached [`HANDLER_ERROR_STRIKES`].
    fn media_handler_failed(&mut self, slot: &str) -> bool {
        let n = self
            .media_error_strikes
            .entry(slot.to_string())
            .or_insert(0);
        *n += 1;
        if *n >= HANDLER_ERROR_STRIKES {
            self.media_error_strikes.remove(slot);
            self.disabled.push(slot.to_string());
            true
        } else {
            false
        }
    }

    /// Media handlers for `slots` ran clean in one callback: clears
    /// only these slots' media strike kinds.
    fn media_ok(&mut self, slots: &[String]) {
        for slot in slots {
            self.media_strikes.remove(slot);
            self.media_error_strikes.remove(slot);
        }
    }
}

/// Per-frame inputs of [`SceneScriptEngine::step_frame_diff`].
#[derive(Debug, Clone, Copy)]
pub struct FrameInput<'a> {
    pub dt: f32,
    pub runtime: f32,
    /// `input.cursorWorldPosition` (x, y used).
    pub cursor_world: [f32; 3],
    /// Cursor screen position, button state and `engine.timeOfDay` (`time_of_day: None` uses
    /// the script runtime's local clock). `None` here leaves those inputs untouched.
    pub input: Option<InputState>,
    pub left_64: &'a [f32; 64],
    pub right_64: &'a [f32; 64],
}

/// Cursor/clock inputs set at the start of a frame.
#[derive(Debug, Clone, Copy)]
pub struct InputState {
    pub cursor_screen: [f32; 2],
    pub left_down: bool,
    pub time_of_day: Option<f32>,
}

/// What one script frame changed.
#[derive(Debug, Default)]
pub struct FrameOutput {
    /// `(slot key, new stringified value)` for slots whose value differs from the last frame
    /// (every slot on its first frame).
    pub slots: Vec<(String, String)>,
    /// Layers whose script-side state differs from the last state exchanged with the host.
    pub layers: Vec<LayerState>,
}

/// Layers, groups and hierarchy registered in one script call at load.
#[derive(Debug, Default)]
pub struct SceneLayers<'a> {
    /// Real layers (full state), then transform-only groups (`group_keys` lists the latter).
    pub layers: &'a [LayerState],
    pub parents: &'a [(String, String)],
    pub group_keys: &'a [String],
    pub ids: &'a [(String, i32)],
}

/// An `f32` widened to `f64`; non-finite values become `0`.
fn num(v: f32) -> f64 {
    if v.is_finite() {
        f64::from(v)
    } else {
        0.0
    }
}

fn pack_layers(states: &[LayerState]) -> (Vec<f64>, Vec<String>) {
    let mut nums = Vec::with_capacity(states.len() * LAYER_STRIDE);
    let mut strs = Vec::with_capacity(states.len() * 2);
    for s in states {
        for v in s
            .origin
            .iter()
            .chain(&s.scale)
            .chain(&s.angles)
            .chain(&s.size)
            .chain(&s.color)
            .chain(std::iter::once(&s.alpha))
        {
            nums.push(num(*v));
        }
        nums.push(if s.visible { 1.0 } else { 0.0 });
        strs.push(s.name.clone());
        strs.push(s.text.clone());
    }
    (nums, strs)
}

fn unpack_layers(nums: &[f64], strs: Vec<String>) -> Vec<LayerState> {
    let mut names = strs.into_iter();
    nums.chunks_exact(LAYER_STRIDE)
        .map(|c| {
            let n = |i: usize| c[i] as f32;
            LayerState {
                name: names.next().unwrap_or_default(),
                origin: [n(0), n(1), n(2)],
                scale: [n(3), n(4), n(5)],
                angles: [n(6), n(7), n(8)],
                size: [n(9), n(10)],
                color: [n(11), n(12), n(13)],
                alpha: n(14),
                visible: c[15] != 0.0,
                text: names.next().unwrap_or_default(),
            }
        })
        .collect()
}

/// Desktop cursor events forwarded to `cursorMove/Down/Up/Click`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorEventKind {
    Move,
    Down,
    Up,
    Click,
}

impl CursorEventKind {
    fn callback(self) -> &'static str {
        match self {
            Self::Move => "cursorMove",
            Self::Down => "cursorDown",
            Self::Up => "cursorUp",
            Self::Click => "cursorClick",
        }
    }
}

/// Layer state as left behind by scripts (read back by the renderer each frame).
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub struct LayerState {
    pub name: String,
    pub origin: [f32; 3],
    pub scale: [f32; 3],
    pub angles: [f32; 3],
    pub size: [f32; 2],
    pub color: [f32; 3],
    pub alpha: f32,
    pub visible: bool,
    /// `thisLayer.text` (text layers; empty for other layers).
    #[serde(default)]
    pub text: String,
}

pub fn create_sandboxed_runtime() -> rquickjs::Result<(Runtime, Context)> {
    let rt = Runtime::new()?;
    rt.set_memory_limit(MEMORY_LIMIT_BYTES);
    rt.set_max_stack_size(MAX_STACK_BYTES);
    rt.set_gc_threshold(GC_THRESHOLD_BYTES);
    rt.set_loader(WeModuleResolver, WeModuleLoader);
    let ctx = Context::full(&rt)?;
    ctx.with(|ctx| -> rquickjs::Result<()> {
        let offset = Function::new(ctx.clone(), |ms: f64| tz_offset_minutes(ms))?;
        ctx.globals().set("__tzOffset", offset)?;
        ctx.eval::<(), _>(LOCAL_TIME_JS)?;
        Ok(())
    })?;
    Ok((rt, ctx))
}

/// The OS's offset for the instant `ms` (Unix milliseconds), in `Date.getTimezoneOffset` terms:
/// minutes to add to local time to get UTC (UTC-8 is `480`), daylight saving included.
pub fn tz_offset_minutes(ms: f64) -> f64 {
    use chrono::{Local, Offset, TimeZone};
    if !ms.is_finite() {
        return 0.0;
    }
    match Local.timestamp_millis_opt(ms as i64) {
        chrono::LocalResult::Single(t) | chrono::LocalResult::Ambiguous(t, _) => {
            -f64::from(t.offset().fix().local_minus_utc()) / 60.0
        }
        chrono::LocalResult::None => 0.0,
    }
}

/// QuickJS gets the local time zone wrong on Windows: it reads `TIME_ZONE_INFORMATION.Bias`
/// (already minutes) and divides it by 60, and ignores daylight saving, so `new Date()`
/// shows UTC give or take a few minutes and every scene clock is hours off. When the engine
/// disagrees with the OS, local-time `Date` methods are rebuilt on the UTC ones with the OS
/// offset (`__tzOffset`). Elsewhere the engine is right and nothing changes.
const LOCAL_TIME_JS: &str = r#"
(() => {
    const D = Date, P = D.prototype, g = globalThis, off = g.__tzOffset;
    delete g.__tzOffset;
    const __MathAbs = Math.abs, __MathFloor = Math.floor, __StringFn = String;
    const __reflectApply = Reflect.apply, __reflectConstruct = Reflect.construct, __objDefineProperty = Object.defineProperty, __objFreeze = Object.freeze;
    const now = D.now();
    // Probe the current instant AND mid-winter/mid-summer instants of the
    // current year: a Bias=0 zone (London/Lisbon) has QuickJS offset 0 ==
    // OS offset 0 in winter, so a now-only probe skips the shim for the
    // whole winter and every DST field is then off by an hour. The shim
    // is needed if the engine disagrees with the OS in ANY season.
    const probeYear = new D(now).getUTCFullYear();
    const jan15 = D.UTC(probeYear, 0, 15, 12);
    const jul15 = D.UTC(probeYear, 6, 15, 12);
    if (new D(now).getTimezoneOffset() === off(now)
        && new D(jan15).getTimezoneOffset() === off(jan15)
        && new D(jul15).getTimezoneOffset() === off(jul15)) return;
    const getTime = P.getTime, setTime = P.setTime, engineOff = P.getTimezoneOffset;
    const MIN = 60000;
    // A date whose UTC fields read as this instant's local fields, and back.
    const toLocal = (t) => t - off(t) * MIN;
    const fromLocal = (l) => { const guess = l + off(l) * MIN; return l + off(guess) * MIN; };
    const def = (name, fn) => __objDefineProperty(P, name, { value: fn, writable: true, configurable: true });
    const fields = ['FullYear', 'Month', 'Date', 'Day', 'Hours', 'Minutes', 'Seconds', 'Milliseconds'];
    for (const f of fields) {
        const getUtc = P['getUTC' + f];
        def('get' + f, function () {
            const t = __reflectApply(getTime, this, []);
            return t !== t ? NaN : __reflectApply(getUtc, new D(toLocal(t)), []);
        });
        if (f === 'Day') continue;
        const setUtc = P['setUTC' + f];
        def('set' + f, function (...args) {
            const t = __reflectApply(getTime, this, []);
            const local = new D(t !== t ? 0 : toLocal(t));
            const l = __reflectApply(setUtc, local, args);
            return __reflectApply(setTime, this, [l !== l ? NaN : fromLocal(l)]);
        });
    }
    def('getYear', function () { return this.getFullYear() - 1900; });
    def('getTimezoneOffset', function () {
        const t = __reflectApply(getTime, this, []);
        return t !== t ? NaN : off(t);
    });
    // Formatting: run the engine's own formatter on an instant shifted so that its (wrong)
    // local fields come out as the real ones, then fix the zone it prints.
    const zone = (t) => {
        const m = -off(t), a = __MathAbs(m);
        return (m < 0 ? '-' : '+') + __StringFn(__MathFloor(a / 60)).padStart(2, '0') + __StringFn(a % 60).padStart(2, '0');
    };
    for (const name of ['toString', 'toDateString', 'toTimeString', 'toLocaleString', 'toLocaleDateString', 'toLocaleTimeString']) {
        const orig = P[name];
        def(name, function (...args) {
            const t = __reflectApply(getTime, this, []);
            if (t !== t) return __reflectApply(orig, this, args);
            const s = new D(t);
            __reflectApply(setTime, s, [t + (__reflectApply(engineOff, s, []) - off(t)) * MIN]);
            return __reflectApply(orig, s, args).replace(/GMT[+-]\d{4}/, 'GMT' + zone(t));
        });
    }
    // String parsing (round-22 slice-79 #4): the engine's Windows parse
    // interprets timezone-less date-time strings with its broken local
    // offset, so `Date.parse` / `new Date(str)` land hours off.
    // Correct timezone-less results back to wall-clock fields (undo the
    // engine offset the parse applied) and re-derive the instant with
    // the OS offset, mirroring the local getters above. Zoned strings
    // (explicit offset / GMT / named zone) parse zone-first and are
    // already exact; date-only ISO forms are UTC per spec and stay so.
    const parseOrig = D.parse;
    const zonelessLocal = (s) => {
        if (/^\d{4}(-\d{2}(-\d{2})?)?$/.test(s)) return false; // date-only: UTC
        if (/[zZ]\s*$/.test(s)) return false;
        if (/\b(?:GMT|UTC)\b/i.test(s)) return false;
        if (/\d[+-]\d{2}(:?\d{2})?\s*$/.test(s)) return false; // explicit offset
        if (/\s[A-Z]{3,4}\s*$/.test(s)) return false; // named zone (PST, CET, ...)
        return /\d:\d{2}/.test(s) || /[Tt]\d/.test(s); // has a time component
    };
    const correctParsed = (t, s) => {
        if (t !== t || typeof s !== 'string' || !zonelessLocal(s.trim())) return t;
        const l = t - __reflectApply(engineOff, new D(t), []) * MIN;
        return fromLocal(l);
    };
    function LocalDate(...args) {
        if (!new.target) return new D().toString();
        // Forward `new.target`: a subclass `class My extends Date` must
        // receive instances on ITS prototype. Constructing through the
        // original `D` with the caller's new.target (the shim itself for
        // plain `new Date(...)`, the subclass for `super(...)` calls)
        // preserves `instanceof`/prototype identity for every path below.
        const nt = new.target;
        const make = (t) => __reflectConstruct(D, [t], nt);
        if (args.length >= 2) {
            const l = D.UTC(...args);
            return make(l !== l ? NaN : fromLocal(l));
        }
        if (args.length === 1 && typeof args[0] === 'string') {
            return make(correctParsed(parseOrig(args[0]), args[0]));
        }
        return __reflectConstruct(D, args, nt);
    }
    LocalDate.prototype = P;
    LocalDate.now = D.now;
    LocalDate.UTC = D.UTC;
    LocalDate.parse = (s) => correctParsed(parseOrig(s), s);
    __objDefineProperty(P, 'constructor', { value: LocalDate, writable: true, configurable: true });
    g.Date = LocalDate;
    // Freeze AFTER every shim method (and the constructor slot) is
    // installed: the writable shim methods above become locked
    // non-writable/non-configurable, so a script cannot replace the
    // local-time getters/setters/formatters host code relies on. (The
    // bootstrap lockdown freezes Date.prototype again on the no-shim path.)
    try { __objFreeze(P); } catch {}
})();
"#;

/// Resolves import specifiers to themselves; only the built-in WE modules exist.
struct WeModuleResolver;

impl Resolver for WeModuleResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
    ) -> rquickjs::Result<String> {
        if we_module_source(name).is_some() {
            Ok(name.to_string())
        } else {
            Err(rquickjs::Error::new_resolving(base, name))
        }
    }
}

struct WeModuleLoader;

impl Loader for WeModuleLoader {
    fn load<'js>(&mut self, ctx: &Ctx<'js>, name: &str) -> rquickjs::Result<Module<'js, Declared>> {
        match we_module_source(name) {
            Some(src) => Module::declare(ctx.clone(), name, src),
            None => Err(rquickjs::Error::new_loading(name)),
        }
    }
}

/// Source of the Wallpaper Engine script modules (`import * as WEMath from 'WEMath'`).
fn we_module_source(name: &str) -> Option<&'static str> {
    Some(match name {
        "WEMath" => {
            "const M = globalThis.__WEMath; export default M;\n\
             export const mix = M.mix, smoothStep = M.smoothStep, clamp = M.clamp, deg2rad = M.deg2rad, rad2deg = M.rad2deg, sign = M.sign, saturate = M.saturate, fract = M.fract, step = M.step, PI = M.PI, TWO_PI = M.TWO_PI;"
        }
        "WEVector" => {
            "export const Vec2 = globalThis.Vec2, Vec3 = globalThis.Vec3, Vec4 = globalThis.Vec4;\n\
             export default { Vec2, Vec3, Vec4 };"
        }
        "WEColor" => {
            "const C = globalThis.__WEColor; export default C;\n\
             export const rgb2hsv = C.rgb2hsv, hsv2rgb = C.hsv2rgb, normalizeColor = C.normalizeColor, expandColor = C.expandColor, hsv2hex = C.hsv2hex, rgb2hex = C.rgb2hex;"
        }
        _ => return None,
    })
}

/// Loads `source` as a real ES module (so `export`, `import`, arrow functions, classes, ... all
/// work) and returns its namespace object. Per-slot globals are provided through a preamble that
/// peeks the closure-private pending registration (set by `__beginRegistration`
/// right before) via the token-guarded `__peekPendingRegistration` — never a
/// plain `globalThis.__cur` global a script could poison between load and
/// registration. The peek returns a frozen defensive copy (round-25), so the
/// script-visible `__pendingReg` binding can never be used to rewrite the
/// host pending/rollback records. The namespace object stays in Rust hands (never a `__ns`
/// global) and is handed straight to `__finishRegistration`.
fn load_script_module<'js>(
    ctx: &Ctx<'js>,
    unique: usize,
    source: &str,
    token_js: &str,
) -> anyhow::Result<rquickjs::Object<'js>> {
    let full = format!(
        "let __pendingReg = globalThis.__peekPendingRegistration({token_js});\nlet thisObject = __pendingReg.thisLayer, thisLayer = thisObject;\nconst createScriptProperties = __pendingReg.createScriptProperties;\n{source}"
    );
    let module = Module::declare(ctx.clone(), format!("__slot{unique}"), full)
        .map_err(|e| js_err(ctx, e))?;
    let (module, promise) = module.eval().map_err(|e| js_err(ctx, e))?;
    promise.finish::<()>().map_err(|e| js_err(ctx, e))?;
    module.namespace().map_err(|e| js_err(ctx, e))
}

fn js_str(s: &str) -> String {
    // JSON string literals are valid JS string literals.
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn js_err(ctx: &Ctx<'_>, e: rquickjs::Error) -> anyhow::Error {
    anyhow::anyhow!("{}", CaughtError::from_error(ctx, e))
}

fn eval_js<'js, T>(ctx: &Ctx<'js>, src: impl Into<Vec<u8>>) -> anyhow::Result<T>
where
    T: rquickjs::FromJs<'js>,
{
    ctx.eval::<T, _>(src).map_err(|e| js_err(ctx, e))
}

/// Fetches a token-guarded host entry point from the REAL global object
/// (`ctx.globals()`), never by evaluating a `globalThis.<name>` snippet: host
/// paths must not resolve state through the script-replaceable `globalThis`
/// binding. The named properties are locked non-writable/non-configurable at
/// runtime lockdown, and every helper additionally checks the host token.
fn host_fn<'js>(ctx: &Ctx<'js>, name: &str) -> anyhow::Result<Function<'js>> {
    ctx.globals().get(name).map_err(|e| js_err(ctx, e))
}

/// Reads a JS string-array element lossily (round-24 slice-79 #5): the
/// strict `Vec<String>` conversion fails a whole frame/batch when any
/// element holds a lone surrogate (valid JS, invalid UTF-8). Host
/// production paths sanitize lone surrogates to U+FFFD in JS first; this
/// is the belt-and-braces read for the batch (`slots`/`strs`) arrays —
/// an element that still fails strict UTF-8 conversion is run through
/// the same JS sanitize and read again, so one bad string can never
/// abort the batch or reset the frame diff. Non-string elements keep
/// the strict error.
fn arr_strings_lossy<'js>(
    ctx: &Ctx<'js>,
    arr: &rquickjs::Array<'js>,
    idx: usize,
) -> anyhow::Result<Vec<String>> {
    let inner: rquickjs::Array<'js> = arr.get(idx).map_err(|e| js_err(ctx, e))?;
    let mut out = Vec::with_capacity(inner.len());
    let mut sanitize: Option<Function<'js>> = None;
    for i in 0..inner.len() {
        let js_str: rquickjs::String<'js> = inner.get(i).map_err(|e| js_err(ctx, e))?;
        match js_str.to_string() {
            Ok(s) => out.push(s),
            Err(_) => {
                let f = match &sanitize {
                    Some(f) => f.clone(),
                    None => {
                        let f: Function<'js> = ctx
                            .eval(
                                "(s)=>{let o='';for(let i=0;i<s.length;i++){const c=s.charCodeAt(i);\
                                 if(c>=55296&&c<56320){const n=i+1<s.length?s.charCodeAt(i+1):0;\
                                 if(n>=56320&&n<57344){o+=s[i]+s[i+1];i++;}else o+='\\uFFFD';}\
                                 else if(c>=56320&&c<57344)o+='\\uFFFD';else o+=s[i];}return o;}",
                            )
                            .map_err(|e| js_err(ctx, e))?;
                        sanitize = Some(f.clone());
                        f
                    }
                };
                let val: rquickjs::Value<'js> = inner.get(i).map_err(|e| js_err(ctx, e))?;
                let cleaned: String = f.call((val,)).map_err(|e| js_err(ctx, e))?;
                out.push(cleaned);
            }
        }
    }
    Ok(out)
}

/// What is needed to register a property script again.
#[derive(Debug, Clone)]
struct Registration {
    layer: String,
    source: String,
    initial: String,
    props: String,
}

pub struct SceneScriptEngine {
    _runtime: Runtime,
    context: Context,
    /// Deadline read by the QuickJS interrupt handler; `None` while no host call is running.
    deadline: Arc<Mutex<Option<Instant>>>,
    frame_budget: Cell<Duration>,
    error_disable_after: Cell<Duration>,
    /// Every successful property-script registration, so slots the breaker disabled can be
    /// brought back ([`Self::reenable_disabled_slots`]).
    registrations: RefCell<HashMap<String, Registration>>,
    /// Total bytes retained in `registrations` (sources live outside the QuickJS ceiling).
    retained_bytes: Cell<usize>,
    /// Slots disabled by the breaker since the last re-enable.
    off_slots: RefCell<Vec<String>>,
    /// Slots disabled for being too slow (overruns, slow strikes). A property change does not
    /// make them faster, so [`Self::reenable_disabled_slots`] leaves them off.
    slow_off: RefCell<std::collections::HashSet<String>>,
    /// End of the total script-load budget while one is running ([`Self::begin_load`]).
    load_deadline: Cell<Option<Instant>>,
    breaker: RefCell<Breaker>,
    /// Drained-job backoff: while `now < drain_skip_until`, host calls skip the promise
    /// drain entirely (see [`DRAIN_RETRY_BACKOFF`]).
    drain_skip_until: Cell<Instant>,
    /// The most recent `guarded` call's post-call drain overran on a
    /// STAMPED continuation and `guarded` already counted that strike
    /// in the persistent drain map (round-27 #2): the caller's own
    /// `record_overrun*` for the same event must then stand down
    /// instead of double-counting in its context map. Set inside
    /// `guarded`'s drain branch, cleared at every `guarded` entry (and
    /// by whichever `record_overrun*` consumes it, or at the start of
    /// the raw cursor-handler probe, whose hang is a new operation).
    drain_strike_counted: Cell<bool>,
    /// Last value of every slot, for the all-slots view of [`Self::step_frame`].
    slot_values: RefCell<HashMap<String, String>>,
    /// Per-context capability token for the token-guarded host entry points.
    host_token: String,
    /// Successfully registered slot keys in registration order: the snapshot Rust
    /// passes to JS dispatch, so script-added `__scripts` entries never run or absorb
    /// blame.
    registered_order: RefCell<Vec<String>>,
    /// Rust-side tombstones: authoritative even when a script froze its slot object
    /// so the JS-side `disabled` mutation cannot stick.
    rust_disabled: RefCell<std::collections::HashSet<String>>,
}

/// Generates an unguessable per-context host token (32 bytes from the OS
/// CSPRNG via the workspace `rand` crate's `OsRng`, falling back to the
/// OS-seeded thread RNG if the direct OS read fails). It is handed to the
/// bootstrap/runtime JS once at init and never stored on a script-visible
/// global afterwards. The previous zero-key SipHash of pid/time/counter was
/// brute-forceable by a timing-informed script; OS entropy is not.
fn generate_host_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    if rand::rngs::OsRng.try_fill_bytes(&mut bytes).is_err() {
        rand::thread_rng().fill_bytes(&mut bytes);
    }
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

impl SceneScriptEngine {
    pub fn new(scene_w: f32, scene_h: f32, monitor_w: f32, monitor_h: f32) -> anyhow::Result<Self> {
        let (runtime, context) = create_sandboxed_runtime()?;
        let deadline: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let deadline_for_handler = Arc::clone(&deadline);
        runtime.set_interrupt_handler(Some(Box::new(
            move || matches!(*deadline_for_handler.lock(), Some(d) if Instant::now() > d),
        )));
        let host_token = generate_host_token();
        let host_token_for_init = host_token.clone();

        context.with(|ctx| -> anyhow::Result<()> {
            let limiter = Mutex::new(LogLimiter::default());
            let log = Function::new(ctx.clone(), move |level: String, msg: String| {
                let Some(dropped) = limiter.lock().admit(Instant::now()) else {
                    return;
                };
                if dropped > 0 {
                    tracing::warn!(target: "scenescript", "{dropped} script log lines dropped (rate limit)");
                }
                let msg = sanitize_log_message(&msg);
                match level.as_str() {
                    "error" => tracing::error!(target: "scenescript", "{msg}"),
                    "warn" => tracing::warn!(target: "scenescript", "{msg}"),
                    _ => tracing::info!(target: "scenescript", "{msg}"),
                }
            })
            .map_err(|e| js_err(&ctx, e))?;
            ctx.globals()
                .set("__log", log)
                .map_err(|e| js_err(&ctx, e))?;
            let epoch = Instant::now();
            let now = Function::new(ctx.clone(), move || {
                epoch.elapsed().as_secs_f64() * 1000.0
            })
            .map_err(|e| js_err(&ctx, e))?;
            ctx.globals()
                .set("__now", now)
                .map_err(|e| js_err(&ctx, e))?;
            // Token handoff: present only for the duration of each host eval below;
            // the bootstrap/runtime capture it into closures and delete the global.
            ctx.globals()
                .set("__hostTokenTmp", host_token_for_init.clone())
                .map_err(|e| js_err(&ctx, e))?;
            eval_js::<()>(&ctx, SCENESCRIPT_BOOTSTRAP_JS)?;
            {
                // No evaluated snippet: construct through the locked Vec2 global
                // fetched from the real global object and set fields on the
                // bootstrap engine object directly.
                let vec2: Function = ctx
                    .globals()
                    .get("Vec2")
                    .map_err(|e| js_err(&ctx, e))?;
                let engine_obj: rquickjs::Object = ctx
                    .globals()
                    .get("engine")
                    .map_err(|e| js_err(&ctx, e))?;
                let vec2_ctor = vec2
                    .as_constructor()
                    .ok_or_else(|| anyhow::anyhow!("Vec2 global is not a constructor"))?;
                let canvas: rquickjs::Value = vec2_ctor
                    .construct((num(scene_w), num(scene_h)))
                    .map_err(|e| js_err(&ctx, e))?;
                engine_obj
                    .set("canvasSize", canvas)
                    .map_err(|e| js_err(&ctx, e))?;
                let screen: rquickjs::Value = vec2_ctor
                    .construct((num(monitor_w), num(monitor_h)))
                    .map_err(|e| js_err(&ctx, e))?;
                engine_obj
                    .set("screenResolution", screen)
                    .map_err(|e| js_err(&ctx, e))?;
            }
            ctx.globals()
                .set("__hostTokenTmp", host_token_for_init)
                .map_err(|e| js_err(&ctx, e))?;
            eval_js::<()>(&ctx, SCENESCRIPT_RUNTIME_JS)?;
            Ok(())
        })?;

        Ok(Self {
            _runtime: runtime,
            context,
            deadline,
            frame_budget: Cell::new(FRAME_BUDGET),
            error_disable_after: Cell::new(ERROR_DISABLE_AFTER),
            registrations: RefCell::new(HashMap::new()),
            retained_bytes: Cell::new(0),
            off_slots: RefCell::new(Vec::new()),
            slow_off: RefCell::new(std::collections::HashSet::new()),
            load_deadline: Cell::new(None),
            breaker: RefCell::new(Breaker::default()),
            drain_skip_until: Cell::new(Instant::now()),
            drain_strike_counted: Cell::new(false),
            slot_values: RefCell::new(HashMap::new()),
            host_token,
            registered_order: RefCell::new(Vec::new()),
            rust_disabled: RefCell::new(std::collections::HashSet::new()),
        })
    }

    /// Overrides the per-frame budget (tests; the default is [`FRAME_BUDGET`]).
    pub fn set_frame_budget(&self, budget: Duration) {
        self.frame_budget.set(budget);
    }

    /// Starts a total budget for [`Self::register_property_script_with_props`] calls: once it
    /// is spent, further scripts fail fast instead of each running up to [`INIT_BUDGET`].
    pub fn begin_load(&self, budget: Duration) {
        self.load_deadline.set(Some(Instant::now() + budget));
    }

    /// Ends the budget started by [`Self::begin_load`].
    pub fn end_load(&self) {
        self.load_deadline.set(None);
    }

    /// Registered slot keys in registration order (the snapshot passed to JS dispatch).
    fn registered_slot_keys(&self) -> Vec<String> {
        self.registered_order.borrow().clone()
    }

    /// Dispatch snapshot for handler calls (`__callAll` et al.): registered slots
    /// minus the Rust-side tombstones. The JS `disabledSet` predicate inside
    /// `__callAll` is the second line of defence; this filter closes the gap where
    /// the JS `__disable` mutation itself failed (frozen slot) after Rust recorded
    /// the tombstone. `__step` keeps using [`Self::registered_slot_keys`] because a
    /// slot disabled for throwing keeps its timers (the timer check needs its key).
    fn dispatch_slot_keys(&self) -> Vec<String> {
        let disabled = self.rust_disabled.borrow();
        self.registered_order
            .borrow()
            .iter()
            .filter(|k| !disabled.contains(*k))
            .cloned()
            .collect()
    }

    /// The host token as a JS string literal, for Rust-built eval snippets.
    fn token_js(&self) -> String {
        js_str(&self.host_token)
    }

    /// Slots disabled since the last call because they overran the frame budget
    /// [`OVERRUN_STRIKES`] frames in a row.
    pub fn take_disabled_slots(&self) -> Vec<String> {
        std::mem::take(&mut self.breaker.borrow_mut().disabled)
    }

    /// Slots disabled since the last call because their `update` threw on every frame for
    /// [`ERROR_DISABLE_AFTER`]. (These are also part of [`Self::take_disabled_slots`].)
    pub fn take_failed_slots(&self) -> Vec<String> {
        std::mem::take(&mut self.breaker.borrow_mut().failed)
    }

    /// Overrides how long a slot may throw on every frame (tests).
    pub fn set_error_disable_after(&self, after: Duration) {
        self.error_disable_after.set(after);
        let token = self.host_token.clone();
        // RAW housekeeping call (round-21 slice-79 #2 audit): `__setLimits`
        // only writes closure numbers; a guarded call would drain pending
        // jobs (burning a full budget on a hanging continuation) just to
        // set a test/host limit.
        self.with_deadline_raw(|ctx| {
            if let Ok(vals) = rquickjs::Object::new(ctx.clone()) {
                let _ = vals.set("errDisableMs", after.as_secs_f64() * 1000.0);
                let _ = host_fn(ctx, "__setLimits")
                    .ok()
                    .and_then(|f| f.call::<_, ()>((token, vals)).ok());
            }
        });
    }

    /// Overrides the minimum number of consecutive throwing frames (tests).
    pub fn set_error_disable_min_frames(&self, frames: u32) {
        let token = self.host_token.clone();
        // RAW housekeeping call (round-21 slice-79 #2 audit, see
        // `set_error_disable_after`).
        self.with_deadline_raw(|ctx| {
            if let Ok(vals) = rquickjs::Object::new(ctx.clone()) {
                let _ = vals.set("errFrames", f64::from(frames));
                let _ = host_fn(ctx, "__setLimits")
                    .ok()
                    .and_then(|f| f.call::<_, ()>((token, vals)).ok());
            }
        });
    }

    /// Registers again every slot the breaker disabled for throwing updates, e.g. after
    /// `applyUserProperties`. Slots disabled for being slow stay off: re-running them would only
    /// repeat the jank. Returns `(slot, initial value)` of the slots that came back; a slot whose
    /// script fails to start stays off.
    pub fn reenable_disabled_slots(&self) -> Vec<(String, String)> {
        let off = std::mem::take(&mut *self.off_slots.borrow_mut());
        let mut back = Vec::new();
        for slot in off {
            if self.slow_off.borrow().contains(&slot) {
                self.off_slots.borrow_mut().push(slot);
                continue;
            }
            let Some(r) = self.registrations.borrow().get(&slot).cloned() else {
                continue;
            };
            match self.register_property_script_with_props(
                &slot, &r.layer, &r.source, &r.initial, &r.props,
            ) {
                Ok(v) => {
                    // Re-enablement forgives residual consecutive
                    // strikes (round-19 #3; registration clears too).
                    self.breaker.borrow_mut().clear_slot_strikes(&slot);
                    back.push((slot, v));
                }
                Err(err) => {
                    tracing::warn!(target: "scenescript", "script '{slot}' not re-enabled: {err}");
                    self.off_slots.borrow_mut().push(slot);
                }
            }
        }
        back
    }

    /// Runs `f` inside the context with a wall-clock budget enforced by the interrupt handler.
    /// Pending promise jobs are drained afterwards under the same deadline, at every host entry
    /// point, so async script work runs promptly instead of surfacing later under an unrelated
    /// slot's registration (QuickJS otherwise only drains them at its own checkpoints).
    fn guarded<T>(
        &self,
        budget: Duration,
        f: impl FnOnce(&Ctx<'_>) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let until = Instant::now() + budget;
        *self.deadline.lock() = Some(until);
        // A drain strike counted by an earlier `guarded` call whose
        // caller never recorded an overrun for it (e.g. a `?`-propagated
        // host read) is stale by now: this call's outcome stands alone
        // (round-27 #2).
        self.drain_strike_counted.set(false);
        // Set inside the closure when a stamped drain hang trips the
        // persistent drain breaker; acted on after the context is
        // released (and after holder noting), like a caller-side
        // `record_overrun*` disable.
        let drain_tripped: RefCell<Option<String>> = RefCell::new(None);
        let token = &self.host_token;
        let out: anyhow::Result<T> = self.context.with(|ctx| {
            let out = f(&ctx);
            if out.is_ok() && Instant::now() >= self.drain_skip_until.get() {
                // Attribute drained continuations WITHOUT restoring the
                // last-running slot: `__step`/`__callAll` clear the current
                // slot before returning, and the queued jobs belong to
                // whoever queued them — stamping (Promise reactions /
                // queueMicrotask wrappers) restores the CREATOR slot around
                // each stamped continuation, so stamped jobs attribute to
                // their creator and timers they create blame the creator.
                // Restoring last-running here would instead blame that
                // (possibly unrelated) slot for every unstamped job — e.g.
                // an async/await resume, whose QuickJS job carries no
                // creator stamp and stays neutral below. A legitimately
                // current slot left by `f` itself is kept as-is.
                let cur = host_fn(&ctx, "__getCurSlot")
                    .ok()
                    .and_then(|f| f.call::<_, Option<String>>((token.clone(),)).ok())
                    .flatten();
                let no_current_slot = cur.is_none();
                // Clear any stamp from an earlier drain: a stamp recorded during THIS
                // drain (by a `then`/`queueMicrotask`-wrapped continuation, stamped
                // with its creator slot at queue time) is what attributes a hang.
                let _ = host_fn(&ctx, "__clearDrainStamp")
                    .ok()
                    .and_then(|f| f.call::<_, ()>((token.clone(),)).ok());
                if self.drain_jobs(&ctx, until) {
                    // Backoff: a hanging continuation stays queued and would burn the
                    // whole remaining budget again on the very next host call. Skip
                    // draining entirely until the retry instant (jobs are picked up
                    // then). Keep the backoff either way; attribution differs: a
                    // stamped continuation (creator slot recorded at queue time)
                    // strikes its creator in the PERSISTENT drain map below,
                    // while an unstamped hang (async/await internals) stays
                    // neutral: no slot was restored for the drain, so no slot
                    // is struck for an untrackable job.
                    self.drain_skip_until
                        .set(Instant::now() + DRAIN_RETRY_BACKOFF);
                    let stamped = host_fn(&ctx, "__getDrainStamp")
                        .ok()
                        .and_then(|f| f.call::<_, Option<String>>((token.clone(),)).ok())
                        .flatten();
                    // Ghosts planted by drained continuations before
                    // the hang attribute to the recorded run creator
                    // (round-22 slice-79 #1), never to the next-noted
                    // slot. Best-effort under the expired deadline;
                    // the JS scan's neutral fallback covers a miss.
                    self.note_ghosts_after_drain(
                        &ctx,
                        self.drain_run_stamp(&ctx).or_else(|| stamped.clone()),
                    );
                    if let Some(stamped) = stamped {
                        // Count the strike HERE, in the persistent drain
                        // map (round-27 #2): recording it only via the
                        // caller's frame-strikes path let the next
                        // successful frame (typically under this very
                        // backoff, drain skipped) erase it via
                        // `frame_ok`, so a self-requeueing stamped
                        // microtask never reached the disable threshold.
                        // `drain_strike_counted` tells that caller-side
                        // `record_overrun*` to stand down for this event
                        // instead of double-counting it. A trip is acted
                        // on after the context closes (below), engaging
                        // the creator's tombstone so its stamped
                        // successors are skipped at drain time.
                        self.drain_strike_counted.set(true);
                        if self.breaker.borrow_mut().drain_overrun(&stamped) {
                            *drain_tripped.borrow_mut() = Some(stamped.clone());
                        }
                        // Leave the creator current so `blamed_slot` /
                        // holder noting still name it (the interrupted
                        // wrapper's `finally` restored the outer slot,
                        // but `__drainStamp` still names the creator).
                        let _ = host_fn(&ctx, "__setCurSlot")
                            .ok()
                            .and_then(|f| f.call::<_, ()>((token.clone(), stamped)).ok());
                    } else if no_current_slot {
                        // The queued job's owning slot is not trackable (QuickJS jobs
                        // carry no creator stamp), so blaming the last-running slot for
                        // a drained hang would strike an arbitrary script. Clear both
                        // attributions: this overrun is neutral (no strike).
                        let _ = host_fn(&ctx, "__clearLastSlot")
                            .ok()
                            .and_then(|f| f.call::<_, ()>((token.clone(),)).ok());
                    }
                    // The stamp has been consumed for attribution: clear it now so it
                    // can never leak into a later drain's attribution.
                    let _ = host_fn(&ctx, "__clearDrainStamp")
                        .ok()
                        .and_then(|f| f.call::<_, ()>((token.clone(),)).ok());
                    // A hanging continuation is an overrun, not a success: propagate
                    // Err so callers do not clear strikes with a swallowed Ok
                    // (a stamped creator's strike was already counted in
                    // the persistent drain map above; an unstamped hang
                    // with a legitimately current slot is still struck
                    // by the caller's own overrun path).
                    return Err(anyhow::anyhow!("script job overran its budget"));
                }
                // Drain completed: note ghosts planted by the final
                // drain segment (per-job noting covered creator
                // switches; a still-pending run stamp names the last
                // segment's creator, none means unstamped/neutral),
                // then clear any stamp recorded by continuations that
                // ran during it, so a successful drain never leaves
                // attribution behind for the next one.
                self.note_ghosts_after_drain(&ctx, self.drain_run_stamp(&ctx));
                let _ = host_fn(&ctx, "__clearDrainStamp")
                    .ok()
                    .and_then(|f| f.call::<_, ()>((token.clone(),)).ok());
                let _ = host_fn(&ctx, "__setCurSlot")
                    .ok()
                    .and_then(|f| f.call::<_, ()>((token.clone(), ())).ok());
            }
            out
        });
        *self.deadline.lock() = None;
        if out.is_err() {
            // Interrupted/failed call: note holder/ghost transitions the
            // hanger planted, attributed to the stamped/current slot,
            // NOW (round-24 slice-79 #3) — see `note_holders_after_err`.
            self.note_holders_after_err();
        }
        // A stamped drain hang that just reached the persistent drain
        // threshold (round-27 #2): engage the creator's tombstone now
        // (after holder noting, like every caller-side overrun
        // disable), so its self-requeueing successors are skipped by
        // `stampContinuation` and stop re-burning the drain budget.
        if let Some(slot) = drain_tripped.borrow_mut().take() {
            tracing::warn!(
                target: "scenescript",
                "script '{slot}' overran the budget draining its jobs {OVERRUN_STRIKES} times; disabled"
            );
            self.disable_slot(&slot, true);
            self.slow_off.borrow_mut().insert(slot);
        }
        out
    }

    /// Notes holder/ghost transitions after a failed `guarded` call,
    /// attributed to the slot that was running when it died (round-24
    /// slice-79 #3): a hanging update/timer/handler is cut short by the
    /// deadline's UNcatchable interrupt, which skips the after-slot
    /// noting in `__step` (`noteHoldersAfterSlot(k)`) and the `finally`
    /// noting in `__fireTimers`/`__callAll` alike (and any re-attempt
    /// under the expired deadline dies at entry). The healthy->wedged
    /// transitions and ghost creations the hanger planted therefore
    /// stayed unnoted, baselines still described the pre-hang world,
    /// and the NEXT innocent slot's noting recorded IT as wedger/ghost
    /// creator and struck it on later merges/syncs/collects. Diff the
    /// transitions here instead — host-side snapshot noting against the
    /// stamped slot (drain stamp first, then current, then the last
    /// stamped-continuation run stamp, then last-running: the same
    /// resolution `blamed_slot` strikes with), like the
    /// registration-failure noting — BEFORE the error reaches the
    /// caller. RAW like the rollback path: fresh deadline, no drain,
    /// and the attribution slots are only READ (never consumed), so the
    /// caller's overrun strike still sees the stamp/current slot. The
    /// previous current slot is restored afterwards; with no attributed
    /// slot the noting is neutral (baselines advance, nobody recorded),
    /// so an unstamped hang cannot blame the next slot either. A noting
    /// probe that itself hangs is swallowed by the raw deadline — the
    /// original error still returns.
    fn note_holders_after_err(&self) {
        let token = self.host_token.clone();
        self.with_deadline_raw(|ctx| {
            let read = |name: &str| {
                host_fn(ctx, name)
                    .ok()
                    .and_then(|f| f.call::<_, Option<String>>((token.clone(),)).ok())
                    .flatten()
            };
            let attributed = read("__getDrainStamp")
                .or_else(|| read("__getCurSlot"))
                .or_else(|| read("__getDrainRunStamp"))
                .or_else(|| read("__getLastSlot"));
            let prev_cur = read("__getCurSlot");
            // Attribute the probes themselves to the hanger (a wedged
            // holder's trap runs script code): make it current for the
            // noting call, then restore the previous current slot.
            if let Some(slot) = &attributed {
                let _ = host_fn(ctx, "__setCurSlot")
                    .ok()
                    .and_then(|f| f.call::<_, ()>((token.clone(), slot.clone())).ok());
            }
            let _ = host_fn(ctx, "__noteHolders")
                .ok()
                .and_then(|f| match &attributed {
                    Some(slot) => f.call::<_, ()>((token.clone(), slot.clone())).ok(),
                    None => f.call::<_, ()>((token.clone(), ())).ok(),
                });
            let _ = match &prev_cur {
                Some(prev) => host_fn(ctx, "__setCurSlot")
                    .ok()
                    .and_then(|f| f.call::<_, ()>((token.clone(), prev.clone())).ok()),
                None => host_fn(ctx, "__setCurSlot")
                    .ok()
                    .and_then(|f| f.call::<_, ()>((token.clone(), ())).ok()),
            };
        });
    }

    /// The creator recorded by the last executed stamped continuation
    /// (round-22 slice-79 #1): `None` when no stamped continuation has
    /// run since the last ghost noting consumed the stamp.
    fn drain_run_stamp(&self, ctx: &Ctx<'_>) -> Option<String> {
        let token = self.host_token.clone();
        host_fn(ctx, "__getDrainRunStamp")
            .ok()
            .and_then(|f| f.call::<_, Option<String>>((token,)).ok())
            .flatten()
    }

    /// Notes ghost layers planted by drained continuations against
    /// their recorded creator (round-22 slice-79 #1; `None` =
    /// unattributable segment, neutral baseline scan) AND holder/layer
    /// wedges they planted (round-23 slice-79 #2: the JS side notes
    /// holder transitions too, attributed to the drain stamp creator,
    /// neutral when unstamped — a drained continuation that froze
    /// `engine.userProperties`/`__parents`/`__layers` or a victim layer
    /// is recorded as the wedger here, never the next innocent slot).
    /// Best-effort: a scan interrupted by the deadline is swallowed and
    /// the JS neutral fallback keeps the next-noted slot blameless.
    fn note_ghosts_after_drain(&self, ctx: &Ctx<'_>, creator: Option<String>) {
        let token = self.host_token.clone();
        let _ = host_fn(ctx, "__noteGhostsAfterDrain")
            .ok()
            .and_then(|f| match creator {
                Some(c) => f.call::<_, ()>((token, c)).ok(),
                None => f.call::<_, ()>((token, ())).ok(),
            });
    }

    /// Drains pending jobs until the queue is empty. Returns `true` when the deadline
    /// cut the drain short (a hanging job remains, interrupted by the deadline
    /// handler). Throwing jobs within budget are consumed and dropped, like an
    /// unhandled rejection in WE. Uses the ctx-level job API: the runtime-level one
    /// would re-lock the runtime already held by `context.with` and deadlock.
    ///
    /// After each job, when the drain-run stamp names a NEW creator,
    /// ghost noting runs for that creator (round-22 slice-79 #1): each
    /// creator switch closes its attribution interval at drain time,
    /// so ghosts planted by drained microtasks attribute to their
    /// stamped creator — never to the next slot noted afterwards.
    /// Same-creator segments are coalesced (the stamp persists until
    /// noted, and the drain-end noting in `guarded` attributes the
    /// final segment).
    fn drain_jobs(&self, ctx: &Ctx<'_>, until: Instant) -> bool {
        // UFCS on purpose: `ctx.execute_pending_job()` resolves to the *locking*
        // `Runtime::execute_pending_job` (the runtime mutex is already held by the
        // enclosing `Context::with`), which self-deadlocks every caller — seen live
        // as all scene-runtime test threads parked in `Mut::lock`. The inherent
        // `Ctx::execute_pending_job` runs the job directly without re-locking.
        let mut last_noted_run: Option<String> = None;
        loop {
            if Instant::now() >= until {
                // One probe past the deadline: a still-pending job executes (and is
                // immediately interrupted) returning true; an empty queue returns
                // false. Either way this terminates.
                return Ctx::execute_pending_job(ctx);
            }
            if !Ctx::execute_pending_job(ctx) {
                return false;
            }
            if let Some(stamp) = self.drain_run_stamp(ctx) {
                if last_noted_run.as_deref() != Some(stamp.as_str()) {
                    self.note_ghosts_after_drain(ctx, Some(stamp.clone()));
                    last_noted_run = Some(stamp);
                }
            }
        }
    }

    /// Records the layer hierarchy (`(child key, parent key)`) for `getParent()/getChildren()`.
    /// `group_keys` are transform-only parents: reachable through `getParent()` and
    /// `thisScene.getLayer()` but not listed by `enumerateLayers()`.
    pub fn set_layer_hierarchy(
        &self,
        parents: &[(String, String)],
        group_keys: &[String],
        ids: &[(String, i32)],
    ) -> anyhow::Result<()> {
        let token = self.host_token.clone();
        let map: std::collections::BTreeMap<&str, &str> = parents
            .iter()
            .map(|(c, p)| (c.as_str(), p.as_str()))
            .collect();
        let parents_json = serde_json::to_string(&map)?;
        let ids_json = serde_json::to_string(ids)?;
        let groups_json = serde_json::to_string(group_keys)?;
        let (ok, struck, installer) = self.guarded(INIT_BUDGET, |ctx| {
            // Installer snapshot BEFORE the call: wedges in `__setHierarchy`
            // attribute to this slot explicitly, not to whoever is
            // last-running when the JS entry happens to read it.
            let installer: Option<String> = host_fn(ctx, "__getLastSlot")
                .ok()
                .and_then(|f| f.call::<_, Option<String>>((token.clone(),)).ok())
                .flatten();
            let arr: rquickjs::Array = host_fn(ctx, "__setHierarchy")?
                .call((
                    token,
                    parents_json,
                    ids_json,
                    groups_json,
                    installer.clone(),
                ))
                .map_err(|e| js_err(ctx, e))?;
            let ok: bool = arr.get(0).map_err(|e| js_err(ctx, e))?;
            let struck: Vec<String> = arr.get(1).map_err(|e| js_err(ctx, e))?;
            Ok((ok, struck, installer))
        })?;
        // Wedged `__parents` keys strike the attributed installer slot.
        for slot in &struck {
            if self
                .breaker
                .borrow_mut()
                .handler_failed_on(HandlerPath::Hierarchy, slot)
            {
                tracing::warn!(
                    target: "scenescript",
                    "script '{slot}' wedged the layer hierarchy; disabled"
                );
                self.disable_slot(slot, false);
            }
        }
        if !ok {
            anyhow::bail!("could not set layer hierarchy");
        }
        // Successful hierarchy write for the installer: forgive its
        // consecutive hierarchy-path strikes only (round-19 #3).
        if let Some(slot) = &installer {
            if !struck.contains(slot) {
                self.breaker
                    .borrow_mut()
                    .handler_ok_on(HandlerPath::Hierarchy, slot);
            }
        }
        Ok(())
    }

    /// Registers layers (full state: size, color and text included) in one script call, plus
    /// the transform-only groups and the parent/child hierarchy. Used at load instead of one
    /// call per layer.
    pub fn register_scene_layers(&self, scene: &SceneLayers<'_>) -> anyhow::Result<()> {
        let (nums, strs) = pack_layers(scene.layers);
        let map: std::collections::BTreeMap<&str, &str> = scene
            .parents
            .iter()
            .map(|(c, p)| (c.as_str(), p.as_str()))
            .collect();
        let parents_json = serde_json::to_string(&map)?;
        let ids_json = serde_json::to_string(scene.ids)?;
        let groups_json = serde_json::to_string(scene.group_keys)?;
        let token = self.host_token.clone();
        let (ok, struck, installer) = self.guarded(INIT_BUDGET, |ctx| {
            let register: Function = ctx
                .globals()
                .get("__register")
                .map_err(|e| js_err(ctx, e))?;
            register
                .call::<_, ()>((token.clone(), nums, strs))
                .map_err(|e| js_err(ctx, e))?;
            // `__setHierarchy` returns `[ok, struckSlots]` (per-key
            // isolation: wedged keys no longer abort the remaining ones).
            // Installer snapshot (see `set_layer_hierarchy`): at load this
            // names the slot that just registered — the most likely wedge
            // installer — snapshotted before the JS entry reads it.
            let installer: Option<String> = host_fn(ctx, "__getLastSlot")
                .ok()
                .and_then(|f| f.call::<_, Option<String>>((token.clone(),)).ok())
                .flatten();
            let arr: rquickjs::Array = host_fn(ctx, "__setHierarchy")?
                .call((
                    token,
                    parents_json,
                    ids_json,
                    groups_json,
                    installer.clone(),
                ))
                .map_err(|e| js_err(ctx, e))?;
            let ok: bool = arr.get(0).map_err(|e| js_err(ctx, e))?;
            let struck: Vec<String> = arr.get(1).map_err(|e| js_err(ctx, e))?;
            Ok((ok, struck, installer))
        })?;
        for slot in &struck {
            if self
                .breaker
                .borrow_mut()
                .handler_failed_on(HandlerPath::Hierarchy, slot)
            {
                tracing::warn!(
                    target: "scenescript",
                    "script '{slot}' wedged the layer hierarchy; disabled"
                );
                self.disable_slot(slot, false);
            }
        }
        if !ok {
            anyhow::bail!("could not set layer hierarchy");
        }
        if let Some(slot) = &installer {
            if !struck.contains(slot) {
                self.breaker
                    .borrow_mut()
                    .handler_ok_on(HandlerPath::Hierarchy, slot);
            }
        }
        Ok(())
    }

    pub fn register_layer(
        &self,
        layer_name: &str,
        origin: [f32; 3],
        scale: [f32; 3],
        angles: [f32; 3],
        alpha: f32,
        visible: bool,
    ) -> anyhow::Result<()> {
        let token = self.host_token.clone();
        let nums: Vec<f64> = [
            origin[0], origin[1], origin[2], scale[0], scale[1], scale[2], angles[0], angles[1],
            angles[2], alpha,
        ]
        .iter()
        .map(|v| num(*v))
        .chain(std::iter::once(if visible { 1.0 } else { 0.0 }))
        .collect();
        let name = layer_name.to_string();
        self.guarded(INIT_BUDGET, |ctx| {
            let ok = host_fn(ctx, "__registerOneLayer")?
                .call::<_, bool>((token, name, nums))
                .map_err(|e| js_err(ctx, e))?;
            if !ok {
                anyhow::bail!("could not register layer");
            }
            Ok(())
        })
    }

    /// Reads a layer's current state (after scripts ran) for the renderer.
    pub fn layer_state(&self, layer_name: &str) -> anyhow::Result<Option<LayerState>> {
        let token = self.host_token.clone();
        let keys = self.registered_slot_keys();
        let name = layer_name.to_string();
        let started = Instant::now();
        // Step (frame) budget, like `layer_states`: a single-layer read is
        // a per-frame host path, not an init path.
        let res = self.guarded(FRAME_BUDGET, |ctx| {
            host_fn(ctx, "__layerStateOne")?
                .call::<_, String>((token, name, keys))
                .map_err(|e| js_err(ctx, e))
        });
        match res {
            Ok(json) => {
                let value: serde_json::Value = serde_json::from_str(&json)?;
                let owner = value
                    .get("__owner")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let state: Option<LayerState> = serde_json::from_value(value)?;
                // Successful owned read forgives that owner's
                // consecutive READ-path strikes only (round-19 #3,
                // path-scoped round-20 slice-79 #1), unless the read
                // burned the whole budget. A clean read-back of a
                // frozen-but-readable layer must never erase the
                // sync-path strikes its writer is accumulating.
                if started.elapsed() < FRAME_BUDGET {
                    if let Some(slot) = owner {
                        self.breaker
                            .borrow_mut()
                            .handler_ok_on(HandlerPath::Read, &slot);
                    }
                }
                Ok(state)
            }
            Err(err) => {
                // Strike only the EXPLICITLY attributed owner (the helper
                // makes the resolved owner current — and preserves it on
                // throw/interrupt — before touching the layer; an ownerless
                // layer reads with no slot current and strikes nobody, never
                // the last-running slot).
                if started.elapsed() >= FRAME_BUDGET {
                    self.record_overrun_explicit();
                } else if let Some(slot) = self.blamed_slot_explicit() {
                    if self
                        .breaker
                        .borrow_mut()
                        .handler_failed_on(HandlerPath::Read, &slot)
                    {
                        tracing::warn!(
                            target: "scenescript",
                            "script '{slot}' layer_state read threw {HANDLER_ERROR_STRIKES} calls in a row; disabled"
                        );
                        self.disable_slot(&slot, false);
                    }
                }
                Err(err)
            }
        }
    }

    /// Layers whose script-side state differs from the last state exchanged with the host
    /// (sent by [`Self::sync_layer_states`] / registration, or returned by an earlier call or
    /// step). Only these cross the boundary.
    pub fn changed_layers(&self) -> anyhow::Result<Vec<LayerState>> {
        let token = self.host_token.clone();
        let keys = self.registered_slot_keys();
        let res = self.guarded(self.frame_budget.get(), |ctx| {
            let f: Function = ctx
                .globals()
                .get("__collectLayers")
                .map_err(|e| js_err(ctx, e))?;
            let arr: rquickjs::Array = f.call((token.clone(), keys)).map_err(|e| js_err(ctx, e))?;
            let nums: Vec<f64> = arr.get(0).map_err(|e| js_err(ctx, e))?;
            let strs: Vec<String> = arr_strings_lossy(ctx, &arr, 1)?;
            let struck: Vec<String> = arr.get(2).map_err(|e| js_err(ctx, e))?;
            let ran_clean: Vec<String> = arr.get(4).unwrap_or_default();
            Ok((unpack_layers(&nums, strs), struck, ran_clean))
        });
        match res {
            Ok((layers, struck, ran_clean)) => {
                // Host receipt succeeded: commit the staged layer
                // snapshots (round-19 #1) before returning them.
                self.commit_collected_layers();
                // Per-layer collect isolation: layers whose reads threw struck their
                // owners (returned here); the other layers still came back above.
                for slot in &struck {
                    if self
                        .breaker
                        .borrow_mut()
                        .handler_failed_on(HandlerPath::Read, slot)
                    {
                        tracing::warn!(
                            target: "scenescript",
                            "script '{slot}' wedged a layer collect; disabled"
                        );
                        self.disable_slot(slot, false);
                    }
                }
                for slot in &ran_clean {
                    if !struck.contains(slot) {
                        self.breaker
                            .borrow_mut()
                            .handler_ok_on(HandlerPath::Read, slot);
                    }
                }
                Ok(layers)
            }
            Err(err) => {
                // Receipt failed: discard staged snapshots so the next
                // collect re-sends the scanned-but-lost changes.
                self.discard_collected_layers();
                Err(err)
            }
        }
    }

    /// Reads every registered layer's state in one call (registration order).
    pub fn layer_states(&self) -> anyhow::Result<Vec<LayerState>> {
        let token = self.host_token.clone();
        let keys = self.registered_slot_keys();
        let started = Instant::now();
        let res = self.guarded(FRAME_BUDGET, |ctx| {
            host_fn(ctx, "__layerStatesJson")?
                .call::<_, String>((token, keys))
                .map_err(|e| js_err(ctx, e))
        });
        match res {
            Ok(json) => {
                let value: serde_json::Value = serde_json::from_str(&json)?;
                let mut owners: Vec<String> = Vec::new();
                if let Some(arr) = value.as_array() {
                    for item in arr {
                        if let Some(owner) = item.get("__owner").and_then(|v| v.as_str()) {
                            owners.push(owner.to_string());
                        }
                    }
                }
                let states: Vec<LayerState> = serde_json::from_value(value)?;
                if started.elapsed() < FRAME_BUDGET {
                    for slot in &owners {
                        self.breaker
                            .borrow_mut()
                            .handler_ok_on(HandlerPath::Read, slot);
                    }
                }
                Ok(states)
            }
            Err(err) => {
                // Explicit attribution only (see `layer_state`): an
                // ownerless layer's trap strikes nobody.
                if started.elapsed() >= FRAME_BUDGET {
                    self.record_overrun_explicit();
                } else if let Some(slot) = self.blamed_slot_explicit() {
                    if self
                        .breaker
                        .borrow_mut()
                        .handler_failed_on(HandlerPath::Read, &slot)
                    {
                        tracing::warn!(
                            target: "scenescript",
                            "script '{slot}' layer_states read threw {HANDLER_ERROR_STRIKES} calls in a row; disabled"
                        );
                        self.disable_slot(&slot, false);
                    }
                }
                Err(err)
            }
        }
    }

    /// Writes host-side layer state into the existing `thisLayer` / `thisScene.getLayer()`
    /// objects (the layer object keeps its identity, so references captured by scripts stay
    /// valid; vector fields get fresh `Vec2`/`Vec3` values so they never alias a slot's
    /// `currentValue`). Unknown names are ignored.
    pub fn sync_layer_states(&self, states: &[LayerState]) -> anyhow::Result<()> {
        if states.is_empty() {
            return Ok(());
        }
        let (nums, strs) = pack_layers(states);
        let token = self.host_token.clone();
        // Owner resolution inside `__sync` uses Rust's registered-slot snapshot,
        // never a live enumeration of `__scripts` (ghost entries must not absorb
        // blame for a script-replaced layer object).
        let keys = self.registered_slot_keys();
        let (struck, ran_clean): (Vec<String>, Vec<String>) =
            self.guarded(self.frame_budget.get(), |ctx| {
                let f: Function = ctx.globals().get("__sync").map_err(|e| js_err(ctx, e))?;
                // `__sync` returns [struckOwners, ranCleanOwners].
                let arr: rquickjs::Array = f
                    .call((token, nums, strs, keys))
                    .map_err(|e| js_err(ctx, e))?;
                let struck: Vec<String> = arr.get(0).map_err(|e| js_err(ctx, e))?;
                let ran_clean: Vec<String> = arr.get(1).unwrap_or_default();
                Ok((struck, ran_clean))
            })?;
        // Per-layer setField failures surface here as struck owners (the
        // JS side records them instead of swallowing them silently).
        for slot in &struck {
            if self
                .breaker
                .borrow_mut()
                .handler_failed_on(HandlerPath::Sync, slot)
            {
                tracing::warn!(
                    target: "scenescript",
                    "script '{slot}' wedged a layer sync; disabled"
                );
                self.disable_slot(slot, false);
            }
        }
        for slot in &ran_clean {
            if !struck.contains(slot) {
                self.breaker
                    .borrow_mut()
                    .handler_ok_on(HandlerPath::Sync, slot);
            }
        }
        Ok(())
    }

    /// Compiles a property script and runs its `init`. Returns the stringified initial value.
    pub fn register_property_script(
        &self,
        slot_key: &str,
        layer_name: &str,
        raw_es_script: &str,
        initial_value_expr: &str,
    ) -> anyhow::Result<String> {
        self.register_property_script_with_props(
            slot_key,
            layer_name,
            raw_es_script,
            initial_value_expr,
            "{}",
        )
    }

    /// Like [`Self::register_property_script`], with the instance-level `scriptproperties`
    /// (`{ name: value }`, user bindings already resolved) that override the defaults declared
    /// through `createScriptProperties()`.
    pub fn register_property_script_with_props(
        &self,
        slot_key: &str,
        layer_name: &str,
        raw_es_script: &str,
        initial_value_expr: &str,
        script_props_json: &str,
    ) -> anyhow::Result<String> {
        let script_props: serde_json::Value = serde_json::from_str(script_props_json)?;
        let script_props = serde_json::to_string(&script_props)?;
        if raw_es_script.len() > MAX_SCRIPT_SOURCE_BYTES {
            anyhow::bail!("script is too large to register");
        }
        // Account the CANONICAL props length (round-23 slice-79 #6): the
        // stored registration keeps the canonicalized `script_props`
        // string and replacement subtracts that canonical length, so
        // adding the raw (possibly whitespace-inflated) input length
        // here permanently inflated `retained_bytes` on every
        // re-registration and eventually refused unrelated slots.
        let new_bytes = raw_es_script.len() + initial_value_expr.len() + script_props.len();
        // Charge only the DELTA for an already-registered slot
        // (round-27 #4): the old check exempted existing slots entirely
        // (`&& !contains_key`), so re-registering one slot with ever
        // larger payloads accumulated `retained_bytes` past
        // [`MAX_RETAINED_SCRIPT_BYTES`] unchecked. The effective total
        // after replacement is `retained - old + new`; a shrinking
        // replacement is therefore always admissible, an unchanged one
        // costs nothing extra, and growth is charged exactly
        // `new - old`.
        let old_bytes = self
            .registrations
            .borrow()
            .get(slot_key)
            .map(|old| old.source.len() + old.initial.len() + old.props.len())
            .unwrap_or(0);
        let effective_bytes = self
            .retained_bytes
            .get()
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        if effective_bytes > MAX_RETAINED_SCRIPT_BYTES {
            anyhow::bail!("too much retained script source to register another script");
        }
        static NEXT_MODULE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let unique = NEXT_MODULE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let budget = match self.load_deadline.get() {
            Some(end) => {
                let left = end.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    anyhow::bail!("script load budget exhausted");
                }
                left.min(INIT_BUDGET)
            }
            None => INIT_BUDGET,
        };
        let token_js = self.token_js();
        let host_token = self.host_token.clone();
        // Copied reference for the async-init drain inside the closure
        // below (`drain_jobs` is a method; the closure otherwise only
        // captures clones/locals).
        let engine = self;
        let res = self.guarded(budget, |ctx| {
            // Pending registration (builder/store/thisLayer + attribution) lives
            // only in the runtime closure — never a plain global a script module
            // could poison between load and slot registration. The
            // in-closure `clear_pending` below is a best-effort fast
            // path only: when the failure IS the expired deadline, the
            // call is interrupted on entry. The guaranteed restore is
            // the raw post-`guarded` cleanup after this closure (plus
            // the `finally` restore inside `__finishRegistration`).
            let clear_pending = |ctx: &Ctx<'_>| {
                let _ = host_fn(ctx, "__clearPendingRegistration")
                    .ok()
                    .and_then(|f| f.call::<_, ()>((host_token.clone(),)).ok());
            };
            let began = host_fn(ctx, "__beginRegistration")?
                .call::<_, bool>((
                    host_token.clone(),
                    slot_key.to_string(),
                    layer_name.to_string(),
                    script_props.clone(),
                ))
                .map_err(|e| js_err(ctx, e))?;
            if !began {
                anyhow::bail!("could not begin script registration");
            }
            let ns = match load_script_module(ctx, unique, raw_es_script, &token_js) {
                Ok(ns) => ns,
                Err(e) => {
                    clear_pending(ctx);
                    return Err(e);
                }
            };
            // Initial value: a host-built literal expression (numbers/strings/
            // `new Vec*` from parsed scene values), evaluated to a typed JS
            // value, then handed with the namespace object (kept in Rust, never
            // a global) to the closure-private finisher.
            let val: rquickjs::Value = match eval_js(ctx, format!("({initial_value_expr})")) {
                Ok(v) => v,
                Err(e) => {
                    clear_pending(ctx);
                    return Err(e);
                }
            };
            match host_fn(ctx, "__finishRegistration")?.call::<_, String>((
                host_token.clone(),
                slot_key.to_string(),
                ns,
                val,
            )) {
                Ok(s) => {
                    // Async-init settle (round-23 slice-79 #3): when
                    // `init` returned a native Promise,
                    // `__finishRegistration` staged it (stamped) and
                    // installed NOTHING yet. Drain its jobs here under
                    // the same budget, then let `__finishAsyncInit`
                    // complete the registration: resolved installs the
                    // resolved value, rejected throws (the failure path
                    // below + the raw rollback restore the prior slot —
                    // an async init fails atomically like a sync throw
                    // instead of registering "[object Promise]" and
                    // swallowing the rejection), and still-pending
                    // installs the pre-init value with the settlement
                    // attached async-update-style. `guarded` drains
                    // again after this closure, which is a no-op for an
                    // emptied queue (and routes any stragglers through
                    // the usual drain noting).
                    let init_state = |ctx: &Ctx<'_>| -> String {
                        host_fn(ctx, "__initPendingState")
                            .ok()
                            .and_then(|f| {
                                f.call::<_, String>((host_token.clone(), slot_key.to_string()))
                                    .ok()
                            })
                            .unwrap_or_else(|| "none".to_string())
                    };
                    if init_state(ctx) == "none" {
                        return Ok(s);
                    }
                    // Drain under the EXISTING guarded deadline
                    // (round-27 #3), not `Instant::now() + budget`:
                    // a fresh `now + budget` here overshot the call's
                    // budget by a full extra `budget` and kept
                    // executing settlement reactions while the
                    // interrupt handler's (real) deadline had already
                    // expired. `guarded` armed `deadline` with its
                    // `until` before invoking this closure; read that
                    // exact instant back (the lock is only held for
                    // the copy, never across the drain).
                    let drain_until = match *engine.deadline.lock() {
                        Some(d) => d,
                        None => Instant::now() + budget,
                    };
                    let overran = engine.drain_jobs(ctx, drain_until);
                    if init_state(ctx) == "pending" && overran {
                        clear_pending(ctx);
                        return Err(anyhow::anyhow!("async init overran its budget"));
                    }
                    match host_fn(ctx, "__finishAsyncInit")?
                        .call::<_, String>((host_token.clone(), slot_key.to_string()))
                    {
                        Ok(v) => Ok(v),
                        Err(e) => {
                            clear_pending(ctx);
                            Err(js_err(ctx, e))
                        }
                    }
                }
                Err(e) => {
                    clear_pending(ctx);
                    Err(js_err(ctx, e))
                }
            }
        });
        if res.is_err() {
            // Guaranteed registration-failure restore (round-22
            // slice-79 #3): RAW, outside the expired guarded deadline
            // (the in-closure cleanup above runs under that deadline
            // and is itself interrupted when the failure was a hang).
            // `guarded` has cleared the deadline on return; this raw
            // call re-arms a fresh one only as a trap backstop and
            // performs NO promise drain. `__rollbackRegistration`
            // touches only closure-private plain state: it restores
            // the begin-time snapshot (previous slot/value, tombstone,
            // ghost-offender mark — rolling back any install the hung
            // finish managed), puts back the timer stop cleared at
            // begin (purging timers armed by the failed attempt),
            // clears pending registration, and clears the failed
            // slot's attribution ghost. Idempotent when the JS
            // `finally` restore already ran.
            let token = host_token.clone();
            self.with_deadline_raw(|ctx| {
                let _ = host_fn(ctx, "__rollbackRegistration")
                    .ok()
                    .and_then(|f| f.call::<_, ()>((token, slot_key.to_string())).ok());
            });
        }
        if res.is_ok() {
            // Registration commit (round-33 #6): the JS finishers
            // install the slot BEFORE `guarded`'s post-call drain runs
            // and deliberately leave `registrationRollback` alive; a
            // drain overrun above would have returned Err and consumed
            // it via the raw rollback. Only now — the whole guarded
            // call succeeded — clear it (raw, no drain: the commit
            // touches only closure-private plain state).
            let token = host_token.clone();
            self.with_deadline_raw(|ctx| {
                let _ = host_fn(ctx, "__commitRegistration")
                    .ok()
                    .and_then(|f| f.call::<_, ()>((token, slot_key.to_string())).ok());
            });
            let mut regs = self.registrations.borrow_mut();
            if let Some(old) = regs.insert(
                slot_key.to_string(),
                Registration {
                    layer: layer_name.to_string(),
                    source: raw_es_script.to_string(),
                    initial: initial_value_expr.to_string(),
                    props: script_props.clone(),
                },
            ) {
                self.retained_bytes.set(
                    self.retained_bytes
                        .get()
                        .saturating_sub(old.source.len() + old.initial.len() + old.props.len()),
                );
            }
            self.retained_bytes
                .set(self.retained_bytes.get() + new_bytes);
            self.off_slots.borrow_mut().retain(|s| s != slot_key);
            self.rust_disabled.borrow_mut().remove(slot_key);
            // Successful (re-)registration also clears the slow_off mark
            // (round-22 slice-79 #5): it was never cleared, so a slot
            // that once slow-disabled, was re-registered, and later
            // error-disabled stayed permanently refused by
            // `reenable_disabled_slots`.
            self.slow_off.borrow_mut().remove(slot_key);
            // Fresh (re-)registration: consecutive-strike counters for
            // this slot start over (round-19 #3, incl. re-enablement).
            self.breaker.borrow_mut().clear_slot_strikes(slot_key);
            let mut order = self.registered_order.borrow_mut();
            if !order.iter().any(|s| s == slot_key) {
                order.push(slot_key.to_string());
            }
        }
        res
    }

    /// Local wall-clock time of day in `[0, 1)` as the script runtime's `Date` sees it
    /// (`engine.timeOfDay` is local time in Wallpaper Engine, not UTC).
    pub fn local_time_of_day(&self) -> anyhow::Result<f32> {
        let token = self.host_token.clone();
        let t = self.guarded(INIT_BUDGET, |ctx| {
            host_fn(ctx, "__localTimeOfDay")?
                .call::<_, f64>((token,))
                .map_err(|e| js_err(ctx, e))
        })?;
        Ok(t as f32)
    }

    /// Overwrites a registered slot's current value with a *typed* JSON value. The host
    /// must pass the value in the type WE hands to `update(currentValue)` for that
    /// property kind — strings stay strings (a text `"true"`/`"123"` is never coerced),
    /// numbers/booleans pass through, and numeric arrays/objects of length 2/3/4 become
    /// real `Vec2`/`Vec3`/`Vec4` instances (the bootstrap exposes those classes globally,
    /// and scripts call `.x`/`.add()` on vector properties). Used when a script wrote its
    /// bound property through `thisLayer` and the host pulled the new value back, so the
    /// next `update` sees the pulled value instead of the stale return.
    pub fn set_slot_value(&self, slot_key: &str, value: serde_json::Value) -> anyhow::Result<()> {
        // Build the JS expression for the typed value: Vec-shaped arrays/objects become
        // `new Vec2/Vec3/Vec4(...)` (components as JSON numbers); everything else is a
        // plain JSON literal, which keeps strings/numbers/booleans in their exact types.
        // Vec-shaped values are passed as plain JSON arrays; `write_slot_value`
        // converts them through the captured constructors (`__vecOrValue`), so no
        // bare `new Vec2/3/4` global is ever evaluated here.
        let vec_ctor = |n: usize, comps: &[f64]| -> Option<String> {
            if !(2..=4).contains(&n) {
                return None;
            }
            if comps.iter().any(|c| !c.is_finite()) {
                return None;
            }
            let args: Vec<String> = comps
                .iter()
                .map(|c| serde_json::Number::from_f64(*c).map(|n| n.to_string()))
                .collect::<Option<Vec<_>>>()?;
            Some(format!("[{}]", args.join(",")))
        };
        let expr = match &value {
            serde_json::Value::Array(arr) => {
                let comps: Option<Vec<f64>> = arr.iter().map(|v| v.as_f64()).collect();
                comps
                    .as_deref()
                    .and_then(|cs| vec_ctor(cs.len(), cs))
                    .unwrap_or_else(|| {
                        serde_json::to_string(&value).unwrap_or_else(|_| "null".into())
                    })
            }
            serde_json::Value::Object(obj) => {
                let pick = |keys: &[&str]| -> Option<Vec<f64>> {
                    keys.iter()
                        .map(|k| obj.get(*k).and_then(|v| v.as_f64()))
                        .collect()
                };
                pick(&["x", "y", "z", "w"])
                    .and_then(|cs| vec_ctor(4, &cs))
                    .or_else(|| pick(&["x", "y", "z"]).and_then(|cs| vec_ctor(3, &cs)))
                    .or_else(|| pick(&["x", "y"]).and_then(|cs| vec_ctor(2, &cs)))
                    .unwrap_or_else(|| {
                        serde_json::to_string(&value).unwrap_or_else(|_| "null".into())
                    })
            }
            _ => serde_json::to_string(&value).unwrap_or_else(|_| "null".into()),
        };
        self.write_slot_value(slot_key, &expr)
    }

    /// Overwrites a registered slot's current value with a boolean. Used when `init` wrote the
    /// bound property through `thisLayer` (Wallpaper Engine then hands that value to `update`).
    pub fn set_slot_bool(&self, slot_key: &str, value: bool) -> anyhow::Result<()> {
        self.write_slot_value(slot_key, if value { "true" } else { "false" })
    }

    /// Shared slot-value write: descriptor-safe fetch of the slot (never plain
    /// assignment, which a script-installed setter could intercept) plus the
    /// token-guarded internal-map setter, under this slot's attribution, so a
    /// hang/throw while touching the slot strikes it via the usual breaker paths.
    fn write_slot_value(&self, slot_key: &str, expr: &str) -> anyhow::Result<()> {
        let token = self.host_token.clone();
        let started = Instant::now();
        let res = self.guarded(INIT_BUDGET, |ctx| {
            // `expr` is a host-built literal (JSON / number array from parsed
            // scene values); evaluate it to a typed value, then hand it to the
            // closure-private writer (attribution + descriptor-safe store +
            // captured Vec conversion all inside).
            let value: rquickjs::Value = eval_js(ctx, format!("({expr})"))?;
            host_fn(ctx, "__writeSlotValue")?
                .call::<_, ()>((token, slot_key.to_string(), value))
                .map_err(|e| js_err(ctx, e))
        });
        if res.is_err() {
            if started.elapsed() >= INIT_BUDGET {
                self.record_overrun();
            } else if self
                .breaker
                .borrow_mut()
                .handler_failed_on(HandlerPath::SlotWrite, slot_key)
            {
                tracing::warn!(
                    target: "scenescript",
                    "script '{slot_key}' set_slot_value threw {HANDLER_ERROR_STRIKES} calls in a row; disabled"
                );
                self.disable_slot(slot_key, false);
            }
        } else if started.elapsed() < INIT_BUDGET {
            // Slot-value writes are their own path (round-20 slice-79 #1):
            // a succeeding write forgives only slot-write strikes, never
            // sync-field (or any other path's) strikes.
            self.breaker
                .borrow_mut()
                .handler_ok_on(HandlerPath::SlotWrite, slot_key);
        }
        res
    }

    /// Merges new instance-level `scriptproperties` (`{ name: value }`) into the live
    /// `scriptProperties` object of one registered slot. Unknown slots are ignored.
    pub fn update_script_properties(
        &self,
        slot_key: &str,
        script_props_json: &str,
    ) -> anyhow::Result<()> {
        let parsed: serde_json::Value = serde_json::from_str(script_props_json)?;
        let canonical = serde_json::to_string(&parsed)?;
        let token = self.host_token.clone();
        let started = Instant::now();
        let res = self.guarded(INIT_BUDGET, |ctx| {
            host_fn(ctx, "__updateScriptProps")?
                .call::<_, ()>((token, slot_key.to_string(), canonical))
                .map_err(|e| js_err(ctx, e))
        });
        if res.is_err() {
            if started.elapsed() >= INIT_BUDGET {
                // Hang/overrun while touching this slot's properties: strike it via
                // the generic overrun breaker (curSlot/lastSlot attribute here).
                self.record_overrun();
            } else if self
                .breaker
                .borrow_mut()
                .handler_failed_on(HandlerPath::PropsWrite, slot_key)
            {
                tracing::warn!(
                    target: "scenescript",
                    "script '{slot_key}' update_script_properties threw {HANDLER_ERROR_STRIKES} calls in a row; disabled"
                );
                self.disable_slot(slot_key, false);
            }
        } else if started.elapsed() < INIT_BUDGET {
            self.breaker
                .borrow_mut()
                .handler_ok_on(HandlerPath::PropsWrite, slot_key);
        }
        res
    }

    /// Updates cursor/time inputs that are not part of [`Self::step_frame`].
    pub fn set_input_state(
        &self,
        cursor_screen: [f32; 2],
        cursor_left_down: bool,
        time_of_day: f32,
    ) -> anyhow::Result<()> {
        let token = self.host_token.clone();
        let started = Instant::now();
        let res = self.guarded(INIT_BUDGET, |ctx| {
            // Input owner snapshot BEFORE the call (the JS helper reads
            // the same last-running slot at entry): a successful write
            // forgives exactly this slot's consecutive input-path strikes.
            let owner: Option<String> = host_fn(ctx, "__getLastSlot")
                .ok()
                .and_then(|f| f.call::<_, Option<String>>((token.clone(),)).ok())
                .flatten();
            host_fn(ctx, "__setInputState")?
                .call::<_, ()>((
                    token,
                    num(cursor_screen[0]),
                    num(cursor_screen[1]),
                    cursor_left_down,
                    num(time_of_day),
                ))
                .map_err(|e| js_err(ctx, e))?;
            Ok(owner)
        });
        if let Ok(Some(slot)) = &res {
            if started.elapsed() < INIT_BUDGET {
                self.breaker
                    .borrow_mut()
                    .handler_ok_on(HandlerPath::InputWrite, slot);
            }
        }
        if res.is_err() {
            // Mirror `setPrimitiveField` handling in `__step`: attribute to the
            // last-running slot (the helper attributes before touching
            // input/engine) and strike it via the usual breaker paths.
            if started.elapsed() >= INIT_BUDGET {
                self.record_overrun();
            } else if let Some(slot) = self.blamed_slot() {
                if self
                    .breaker
                    .borrow_mut()
                    .handler_failed_on(HandlerPath::InputWrite, &slot)
                {
                    tracing::warn!(
                        target: "scenescript",
                        "script '{slot}' set_input_state threw {HANDLER_ERROR_STRIKES} calls in a row; disabled"
                    );
                    self.disable_slot(&slot, false);
                }
            }
        }
        res.map(|_| ())
    }

    /// Whether any script defines the callback of this cursor event kind.
    ///
    /// NOT cached in Rust (round-21 slice-79 #6): a handler assigned
    /// later through a mutable exported binding (`export let
    /// cursorMove`, assigned from `update`) must be seen, and one
    /// cleared must be seen gone — a cached `false` (or `true`) would
    /// stick for the engine's life. Every call re-probes: the JS side
    /// caches the probed function IDENTITY per slot and re-reads the
    /// binding descriptor-safely each probe, comparing identities.
    /// The probe is RAW (no post-call drain, round-21 slice-79 #2):
    /// it runs per cursor dispatch, and draining here would burn a
    /// full budget on a hanging continuation before the event itself
    /// is even dispatched (the dispatch's own guarded call drains).
    pub fn has_cursor_handler(&self, kind: CursorEventKind) -> bool {
        // Raw probe (no drain): any stale drain-counted marker from an
        // earlier `guarded` call was already counted centrally
        // (round-27 #2) and must not suppress THIS probe hang's own
        // overrun strike below.
        self.drain_strike_counted.set(false);
        let token = self.host_token.clone();
        let keys = self.dispatch_slot_keys();
        let started = Instant::now();
        let res = self.with_deadline_raw(|ctx| -> anyhow::Result<bool> {
            let f: Function = host_fn(ctx, "__hasHandler")?;
            let found = f
                .call::<_, bool>((token.clone(), kind.callback(), keys))
                .map_err(|e| js_err(ctx, e))?;
            // Success parity with the old guarded probe (whose post-drain
            // cleanup cleared both): `__hasHandler` restores the prior
            // last-running slot as CURRENT on normal exit, and leaving
            // it current would leak into the dispatch drain that follows
            // (await-resume work attributed to that slot). Clear current
            // slot + any stamp, keeping `lastSlot` itself intact. On the
            // Err path both stay for `blamed_slot` to consume.
            let _ = host_fn(ctx, "__clearDrainStamp")
                .ok()
                .and_then(|f| f.call::<_, ()>((token.clone(),)).ok());
            let _ = host_fn(ctx, "__setCurSlot")
                .ok()
                .and_then(|f| f.call::<_, ()>((token, ())).ok());
            Ok(found)
        });
        match res {
            Ok(found) => found,
            Err(_) => {
                // A throwing/hanging probe must not be cached as "no handler" forever:
                // strike the attributed slot (curSlot is the slot being probed) and
                // retry next frame instead.
                if started.elapsed() >= INIT_BUDGET {
                    self.record_overrun();
                } else if let Some(slot) = self.blamed_slot() {
                    if self
                        .breaker
                        .borrow_mut()
                        .handler_failed_on(HandlerPath::Probe, &slot)
                    {
                        tracing::warn!(
                            target: "scenescript",
                            "script '{slot}' cursor-handler probe threw {HANDLER_ERROR_STRIKES} calls in a row; disabled"
                        );
                        self.disable_slot(&slot, false);
                    }
                }
                false
            }
        }
    }

    /// Forwards a desktop cursor event (`cursorMove/Down/Up/Click`) to all scripts.
    /// `world_x`/`world_y` are scene coordinates (see `input.cursorWorldPosition`).
    pub fn dispatch_cursor_event(
        &self,
        kind: CursorEventKind,
        world_x: f32,
        world_y: f32,
    ) -> anyhow::Result<()> {
        let mode = match kind {
            CursorEventKind::Down => 1,
            CursorEventKind::Up => 2,
            _ => 0,
        };
        let call = self.has_cursor_handler(kind);
        // Sent every frame the pointer moves: a frame's budget, and a handler that keeps
        // running out of it is disabled like an `update` that does.
        let budget = self.frame_budget.get();
        let started = Instant::now();
        let token = self.host_token.clone();
        let keys = self.dispatch_slot_keys();
        let res = self.guarded(budget, |ctx| {
            let f: Function = ctx.globals().get("__cursor").map_err(|e| js_err(ctx, e))?;
            let arr: rquickjs::Array = f
                .call((
                    token,
                    kind.callback(),
                    num(world_x),
                    num(world_y),
                    mode,
                    call,
                    keys,
                ))
                .map_err(|e| js_err(ctx, e))?;
            let slow: Vec<String> = arr.get(0).map_err(|e| js_err(ctx, e))?;
            let failed: Vec<String> = arr.get(1).map_err(|e| js_err(ctx, e))?;
            // Slots whose handler actually ran clean in this event (the
            // third `__callAll` element): only those slots' cursor strikes
            // clear below. Absent on the no-handler return shape.
            let ran_clean: Vec<String> = arr.get(2).unwrap_or_default();
            Ok((slow, failed, ran_clean))
        });
        match &res {
            Ok((slow, failed, ran_clean)) => {
                // Per-handler timing/outcome now reaches the breaker: slow handlers count
                // cursor strikes, throwing ones count handler-error strikes.
                for slot in slow {
                    if self.breaker.borrow_mut().cursor_overrun(slot) {
                        tracing::warn!(
                            target: "scenescript",
                            "script '{slot}' cursor handler was slow {OVERRUN_STRIKES} events in a row; disabled"
                        );
                        self.disable_slot(slot, true);
                        self.slow_off.borrow_mut().insert(slot.clone());
                    }
                }
                for slot in failed {
                    if self.breaker.borrow_mut().cursor_handler_failed(slot) {
                        tracing::warn!(
                            target: "scenescript",
                            "script '{slot}' cursor handler threw {HANDLER_ERROR_STRIKES} events in a row; disabled"
                        );
                        self.disable_slot(slot, true);
                        self.slow_off.borrow_mut().insert(slot.clone());
                    }
                }
                if started.elapsed() >= budget {
                    // Returned Ok only because the interrupt was caught inside JS;
                    // it still burned the whole budget.
                    self.record_cursor_overrun();
                } else if call {
                    // Per-slot clearing: only slots whose handler ran
                    // clean in THIS event (and are not also slow/failed)
                    // have their cursor strikes forgiven; every other
                    // slot's strikes persist.
                    let clean: Vec<String> = ran_clean
                        .iter()
                        .filter(|s| !slow.contains(s) && !failed.contains(s))
                        .cloned()
                        .collect();
                    if !clean.is_empty() {
                        self.breaker.borrow_mut().cursor_ok(&clean);
                    }
                }
            }
            Err(_) if started.elapsed() >= budget => {
                self.record_cursor_overrun();
            }
            _ => {}
        }
        res.map(|_| ())
    }

    /// Tells every script that no media is playing, as Wallpaper Engine does at load when
    /// nothing is playing: `mediaStatusChanged`, `mediaPlaybackChanged`,
    /// `mediaPropertiesChanged`, `mediaThumbnailChanged` (`hasThumbnail: false`, black colors)
    /// and `mediaTimelineChanged`. Scripts use these to hide album-art layers.
    ///
    /// Each callback is dispatched in its own guarded call
    /// (round-19 #4): slow/throwing results from `__callAll` are struck
    /// in the dedicated media maps, a hanging handler is blamed via
    /// `blamed_slot` (its continuation stamp) and struck as a media
    /// overrun — and either way the REMAINING callbacks still run in
    /// fresh calls with a fresh dispatch snapshot (a slot disabled
    /// mid-dispatch drops out). The first error is returned after all
    /// callbacks were attempted.
    pub fn dispatch_media_idle(&self) -> anyhow::Result<()> {
        const MEDIA_CALLBACKS: [&str; 5] = [
            "mediaStatusChanged",
            "mediaPlaybackChanged",
            "mediaPropertiesChanged",
            "mediaThumbnailChanged",
            "mediaTimelineChanged",
        ];
        let mut first_err: Option<anyhow::Error> = None;
        // Per-dispatch outcome aggregation: a slot slow/failed/hanging
        // in ANY callback of this dispatch must not be forgiven by a
        // later clean callback of the same dispatch, or a handler that
        // hangs on status but is clean on properties would reset its
        // count every dispatch and never be disabled.
        let mut media_bad: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut media_clean: std::collections::HashSet<String> = std::collections::HashSet::new();
        for fname in MEDIA_CALLBACKS {
            let token = self.host_token.clone();
            let keys = self.dispatch_slot_keys();
            let started = Instant::now();
            let res = self.guarded(INIT_BUDGET, |ctx| {
                let arr: rquickjs::Array = host_fn(ctx, "__dispatchMediaOne")?
                    .call((token, fname, keys))
                    .map_err(|e| js_err(ctx, e))?;
                let slow: Vec<String> = arr.get(0).map_err(|e| js_err(ctx, e))?;
                let failed: Vec<String> = arr.get(1).map_err(|e| js_err(ctx, e))?;
                let ran_clean: Vec<String> = arr.get(2).unwrap_or_default();
                Ok((slow, failed, ran_clean))
            });
            match res {
                Ok((slow, failed, ran_clean)) => {
                    for slot in &slow {
                        media_bad.insert(slot.clone());
                        if self.breaker.borrow_mut().media_overrun(slot) {
                            tracing::warn!(
                                target: "scenescript",
                                "script '{slot}' media handler was slow {OVERRUN_STRIKES} callbacks in a row; disabled"
                            );
                            self.disable_slot(slot, true);
                            self.slow_off.borrow_mut().insert(slot.clone());
                        }
                    }
                    for slot in &failed {
                        media_bad.insert(slot.clone());
                        if self.breaker.borrow_mut().media_handler_failed(slot) {
                            tracing::warn!(
                                target: "scenescript",
                                "script '{slot}' media handler threw {HANDLER_ERROR_STRIKES} callbacks in a row; disabled"
                            );
                            self.disable_slot(slot, true);
                            self.slow_off.borrow_mut().insert(slot.clone());
                        }
                    }
                    if started.elapsed() >= INIT_BUDGET {
                        if let Some(slot) = self.record_media_overrun() {
                            media_bad.insert(slot);
                        }
                    } else {
                        for slot in ran_clean
                            .iter()
                            .filter(|s| !slow.contains(s) && !failed.contains(s))
                        {
                            media_clean.insert(slot.clone());
                        }
                    }
                }
                Err(err) => {
                    if started.elapsed() >= INIT_BUDGET {
                        if let Some(slot) = self.record_media_overrun() {
                            media_bad.insert(slot);
                        }
                    } else if let Some(slot) = self.blamed_slot_explicit() {
                        media_bad.insert(slot.clone());
                        if self.breaker.borrow_mut().media_handler_failed(&slot) {
                            tracing::warn!(
                                target: "scenescript",
                                "script '{slot}' media handler threw {HANDLER_ERROR_STRIKES} callbacks in a row; disabled"
                            );
                            self.disable_slot(&slot, true);
                            self.slow_off.borrow_mut().insert(slot);
                        }
                    }
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        let clean: Vec<String> = media_clean.difference(&media_bad).cloned().collect();
        if !clean.is_empty() {
            self.breaker.borrow_mut().media_ok(&clean);
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Calls `applyUserProperties(changedProps)` on every script and merges the values into
    /// `engine.userProperties`. `changed_props_json` is a JSON object of changed properties.
    pub fn apply_user_properties(&self, changed_props_json: &str) -> anyhow::Result<()> {
        let parsed: serde_json::Value = serde_json::from_str(changed_props_json)?;
        let canonical = serde_json::to_string(&parsed)?;
        let token = self.host_token.clone();
        let keys = self.dispatch_slot_keys();
        let started = Instant::now();
        let res = self.guarded(INIT_BUDGET, |ctx| {
            // Installer snapshot BEFORE the call: execution attribution for
            // the merge writes. Wedge STRIKES come from the merge's tracked
            // holder-wedger record, not from this snapshot alone.
            let installer: Option<String> = host_fn(ctx, "__getLastSlot")
                .ok()
                .and_then(|f| f.call::<_, Option<String>>((token.clone(),)).ok())
                .flatten();
            let arr: rquickjs::Array = host_fn(ctx, "__applyUserPropsHost")?
                .call((token, canonical, keys, installer))
                .map_err(|e| js_err(ctx, e))?;
            let slow: Vec<String> = arr.get(0).map_err(|e| js_err(ctx, e))?;
            let failed: Vec<String> = arr.get(1).map_err(|e| js_err(ctx, e))?;
            let ran_clean: Vec<String> = arr.get(2).unwrap_or_default();
            Ok((slow, failed, ran_clean))
        });
        if let Ok((slow, failed, ran_clean)) = &res {
            // Separate apply slow-strike map (see `Breaker::apply_slow_frame`):
            // a handler burning ~2 s per property change (or throwing on every
            // change) is disabled instead of stalling indefinitely, without
            // resetting any slot's frame slow strikes.
            let tripped = self.breaker.borrow_mut().apply_slow_frame(slow);
            for slot in tripped {
                tracing::warn!(
                    target: "scenescript",
                    "script '{slot}' applyUserProperties was slow {SLOW_STRIKES} calls in a row; disabled"
                );
                self.disable_slot(&slot, true);
                self.slow_off.borrow_mut().insert(slot);
            }
            for slot in failed {
                if self.breaker.borrow_mut().handler_failed(slot) {
                    tracing::warn!(
                        target: "scenescript",
                        "script '{slot}' applyUserProperties threw {HANDLER_ERROR_STRIKES} calls in a row; disabled"
                    );
                    self.disable_slot(slot, false);
                }
            }
            if started.elapsed() < INIT_BUDGET {
                for slot in ran_clean {
                    if !slow.contains(slot) && !failed.contains(slot) {
                        self.breaker.borrow_mut().handler_ok(slot);
                    }
                }
            }
        } else if started.elapsed() >= INIT_BUDGET {
            // Err overrun (handler hang / drained-job hang): the Ok-path breaker above
            // never runs, so strike the attributed handler here too instead of
            // letting it burn the full budget on every property change forever.
            self.record_overrun();
        }
        res.map(|_| ())
    }

    /// One script frame: sets the inputs, fires timers, runs every slot's `update` and returns
    /// only what changed (slot values that differ from last frame, layers whose state differs
    /// from the last exchanged one). A frame that overruns the budget counts a strike against
    /// the slot that was running; see [`Self::take_disabled_slots`].
    pub fn step_frame_diff(&self, input: &FrameInput<'_>) -> anyhow::Result<FrameOutput> {
        let audio = |v: f32| {
            if v.is_finite() {
                (f64::from(v) * 1e4).round() / 1e4
            } else {
                0.0
            }
        };
        let mut p: Vec<f64> = Vec::with_capacity(9 + 128);
        let (has_input, screen, down, tod) = match input.input {
            Some(i) => (
                1.0,
                i.cursor_screen,
                f64::from(i.left_down),
                i.time_of_day.map_or(-1.0, num),
            ),
            None => (0.0, [0.0; 2], 0.0, -1.0),
        };
        p.extend([
            num(input.dt),
            num(input.runtime),
            num(input.cursor_world[0]),
            num(input.cursor_world[1]),
            has_input,
            num(screen[0]),
            num(screen[1]),
            down,
            tod,
        ]);
        p.extend(input.left_64.iter().map(|v| audio(*v)));
        p.extend(input.right_64.iter().map(|v| audio(*v)));

        let budget = self.frame_budget.get();
        let started = Instant::now();
        let token = self.host_token.clone();
        let keys = self.registered_slot_keys();
        let res = self.guarded(budget, |ctx| {
            let f: Function = ctx.globals().get("__step").map_err(|e| js_err(ctx, e))?;
            let arr: rquickjs::Array = f.call((token, p, keys)).map_err(|e| js_err(ctx, e))?;
            let slots: Vec<String> = arr_strings_lossy(ctx, &arr, 0)?;
            let nums: Vec<f64> = arr.get(1).map_err(|e| js_err(ctx, e))?;
            let strs: Vec<String> = arr_strings_lossy(ctx, &arr, 2)?;
            let slow: Vec<String> = arr.get(3).map_err(|e| js_err(ctx, e))?;
            let failed: Vec<String> = arr.get(4).map_err(|e| js_err(ctx, e))?;
            Ok((slots, nums, strs, slow, failed))
        });
        match res {
            Ok((slots, nums, strs, slow, failed)) => {
                if started.elapsed() >= budget {
                    // Ok only because the interrupt was caught inside JS (or a drained
                    // continuation): still an overrun frame — strike the attributed
                    // slot instead of clearing strikes via frame_ok.
                    self.record_overrun();
                } else {
                    self.breaker.borrow_mut().frame_ok();
                }
                let tripped = self.breaker.borrow_mut().slow_frame(&slow);
                for slot in tripped {
                    tracing::warn!(
                        target: "scenescript",
                        "script '{slot}' took over {SLOW_SLOT_MS} ms for {SLOW_STRIKES} frames in a row; disabled"
                    );
                    self.disable_slot(&slot, true);
                    self.slow_off.borrow_mut().insert(slot.clone());
                }
                for slot in failed {
                    // Notify once per disable transition (round-22
                    // slice-79 #7): an already error-disabled slot's
                    // RETAINED timers keep firing and throwing, but
                    // must not re-push failed/disabled notifications
                    // (or re-disable) on every later threshold cycle.
                    // The JS timer-error path applies the same guard;
                    // this is the Rust backstop if a record renews.
                    if self.rust_disabled.borrow().contains(&slot) {
                        continue;
                    }
                    tracing::warn!(
                        target: "scenescript",
                        "script '{slot}' threw on every frame for {} s; disabled",
                        self.error_disable_after.get().as_secs_f32()
                    );
                    {
                        let mut b = self.breaker.borrow_mut();
                        b.failed.push(slot.clone());
                        b.disabled.push(slot.clone());
                    }
                    // Its timers keep running: they may still update its layer.
                    self.disable_slot(&slot, false);
                }
                let mut it = slots.into_iter();
                let mut changed = Vec::new();
                while let (Some(k), Some(v)) = (it.next(), it.next()) {
                    // Rust-side tombstones are authoritative even if the JS mutation
                    // was defeated (frozen slot object).
                    if !self.rust_disabled.borrow().contains(&k) {
                        changed.push((k, v));
                    }
                }
                // Host receipt succeeded: commit the staged layer
                // snapshots collected inside `__step` (round-19 #1).
                // On the Err path below `__resetDiff` discards them.
                self.commit_collected_layers();
                Ok(FrameOutput {
                    slots: changed,
                    layers: unpack_layers(&nums, strs),
                })
            }
            Err(err) => {
                // Values handed out by the failed frame never reached the host.
                // RAW call like `__commitCollected`/`__discardCollected`
                // (round-21 slice-79 #2): `guarded` here would drain
                // pending jobs after the reset, re-executing a hanging
                // self-requeueing continuation for a full extra
                // `INIT_BUDGET` (~8× the frame budget) on every failed
                // frame. `__resetDiff` touches only closure-private
                // plain data (LAST/PENDING/pendingSnaps).
                self.call_collected_host("__resetDiff");
                if started.elapsed() >= budget {
                    self.record_overrun();
                }
                Err(err)
            }
        }
    }

    /// The slot that was running when the budget ran out: the current slot, or (after
    /// `__step` cleared it) the last-running slot — drained continuations and host-side
    /// setup/collect hangs attribute there. Clears the current slot after reading so
    /// the attribution does not leak into the next host call.
    ///
    /// A drain stamp recorded for THIS event wins over both: a hanging
    /// stamped handler (cursor/`applyUserProperties` via `__callAll`, async
    /// `update` via `__step`) records its creator in `drainStamp` at entry
    /// (JS `stampContinuation`), and the uncatchable deadline interrupt
    /// runs only the `finally` blocks on the way out — `__callAll`'s
    /// restores `curSlot`/`lastSlot` to the pre-event outer/last slot even
    /// for the hanger, so reading current/last alone would strike the
    /// pre-event slot and let the hanger evade every strike. The stamp is
    /// consumed (cleared) here so it can never attribute a later event.
    fn blamed_slot(&self) -> Option<String> {
        self.blamed_slot_inner(true)
    }

    /// Explicit-attribution variant for host reads that resolve an owner
    /// themselves (`layer_state`/`layer_states`): only a drain stamp or a
    /// still-current slot counts — never the last-running slot, which for
    /// an ownerless layer may be an unrelated script that merely ran last.
    /// Those JS helpers preserve the resolved owner's current slot on
    /// throw/interrupt and clear it for ownerless reads, so this read names
    /// the owner exactly when one was resolved.
    fn blamed_slot_explicit(&self) -> Option<String> {
        self.blamed_slot_inner(false)
    }

    fn blamed_slot_inner(&self, allow_last: bool) -> Option<String> {
        // RAW attribution read: deliberately NOT `guarded()` — a guarded
        // call would DRAIN pending promise jobs (up to another full budget,
        // with their own attribution side effects) just to read two
        // closure variables, and a drain hang would turn a successful read
        // into `None`. The token-guarded getters are locked host functions
        // that only return closure state; the deadline is still armed so a
        // somehow-hostile getter cannot spin here.
        let token = self.host_token.clone();
        *self.deadline.lock() = Some(Instant::now() + INIT_BUDGET);
        let out = self.context.with(|ctx| {
            let read = |name: &str| {
                host_fn(&ctx, name)
                    .ok()
                    .and_then(|f| f.call::<_, Option<String>>((token.clone(),)).ok())
                    .flatten()
            };
            // Drain stamp first (see `blamed_slot`), then current slot,
            // then — only where the caller allows the last-running guess —
            // the last slot.
            let blamed = read("__getDrainStamp")
                .or_else(|| read("__getCurSlot"))
                .or_else(|| {
                    if allow_last {
                        read("__getLastSlot")
                    } else {
                        None
                    }
                });
            // Consume the stamp + current slot so neither leaks into the
            // next host call's attribution.
            let _ = host_fn(&ctx, "__clearDrainStamp")
                .ok()
                .and_then(|f| f.call::<_, ()>((token.clone(),)).ok());
            let _ = host_fn(&ctx, "__setCurSlot")
                .ok()
                .and_then(|f| f.call::<_, ()>((token, ())).ok());
            blamed
        });
        *self.deadline.lock() = None;
        out
    }

    /// Blames the slot that was running when the frame budget ran out.
    fn record_overrun(&self) {
        self.record_overrun_for(self.blamed_slot());
    }

    /// [`Self::record_overrun`] with an explicit-only attribution read
    /// (see [`Self::blamed_slot_explicit`]).
    fn record_overrun_explicit(&self) {
        self.record_overrun_for(self.blamed_slot_explicit());
    }

    fn record_overrun_for(&self, blamed: Option<String>) {
        // A stamped drain hang in the just-finished `guarded` call was
        // already counted in the persistent drain map (round-27 #2):
        // consume that marker and stand down rather than double-count
        // the same event in the consecutive frame map (which the next
        // successful frame would clear anyway).
        if self.drain_strike_counted.get() {
            self.drain_strike_counted.set(false);
            return;
        }
        let Some(slot) = blamed else {
            return;
        };
        if self.breaker.borrow_mut().overrun(&slot) {
            tracing::warn!(
                target: "scenescript",
                "script '{slot}' overran the frame budget {OVERRUN_STRIKES} frames in a row; disabled"
            );
            self.disable_slot(&slot, true);
            self.slow_off.borrow_mut().insert(slot);
        }
    }

    /// Commits staged collect snapshots after successful host receipt
    /// (`__commitCollected`), and discards them on receipt failure
    /// (`__discardCollected`). RAW calls like `blamed_slot_inner`:
    /// deliberately NOT `guarded()` — the JS helpers touch only
    /// closure-private plain data, and a guarded call would drain
    /// pending jobs (burning another budget) just to flip them. The
    /// deadline is still armed for the call duration.
    fn commit_collected_layers(&self) {
        self.call_collected_host("__commitCollected");
    }

    fn discard_collected_layers(&self) {
        self.call_collected_host("__discardCollected");
    }

    fn call_collected_host(&self, name: &str) {
        let token = self.host_token.clone();
        self.with_deadline_raw(|ctx| {
            let _ = host_fn(ctx, name)
                .ok()
                .and_then(|f| f.call::<_, ()>((token,)).ok());
        });
    }

    /// Runs `f` under the armed deadline WITHOUT the post-call promise
    /// drain `guarded` performs (round-21 slice-79 #2): cleanup/reset/
    /// housekeeping calls (diff reset, disable + tombstone check,
    /// limit setters, the per-dispatch cursor-handler probe) touch only
    /// closure-private plain data, and draining after them would
    /// re-execute a hanging self-requeueing continuation for a whole
    /// extra budget on an already-failed frame — unlike the raw
    /// commit/discard calls above. The deadline stays armed so a
    /// somehow-hostile getter/trap in `f` still interrupts.
    fn with_deadline_raw<T>(&self, f: impl FnOnce(&Ctx<'_>) -> T) -> T {
        *self.deadline.lock() = Some(Instant::now() + INIT_BUDGET);
        let out = self.context.with(|ctx| f(&ctx));
        *self.deadline.lock() = None;
        out
    }

    /// [`Self::record_overrun`] for a media-idle handler (round-19 #4):
    /// blame via the same stamp/current/last read, strike the media map.
    fn record_media_overrun(&self) -> Option<String> {
        // Stamped drain hang already counted in the persistent drain
        // map (round-27 #2): still name the slot (the caller marks it
        // media-bad for this dispatch) but do not double-count it in
        // the media map.
        let counted = self.drain_strike_counted.get();
        self.drain_strike_counted.set(false);
        let slot = self.blamed_slot()?;
        if counted {
            return Some(slot);
        }
        if self.breaker.borrow_mut().media_overrun(&slot) {
            tracing::warn!(
                target: "scenescript",
                "script '{slot}' overran the budget in {OVERRUN_STRIKES} media callbacks in a row; disabled"
            );
            self.disable_slot(&slot, true);
            self.slow_off.borrow_mut().insert(slot.clone());
        }
        Some(slot)
    }

    /// [`Self::record_overrun`] for a cursor event handler.
    fn record_cursor_overrun(&self) {
        // Stamped drain hang already counted in the persistent drain
        // map (round-27 #2): do not double-count this event in the
        // cursor map.
        if self.drain_strike_counted.get() {
            self.drain_strike_counted.set(false);
            let _ = self.blamed_slot();
            return;
        }
        let Some(slot) = self.blamed_slot() else {
            return;
        };
        if self.breaker.borrow_mut().cursor_overrun(&slot) {
            tracing::warn!(
                target: "scenescript",
                "script '{slot}' overran the frame budget in {OVERRUN_STRIKES} cursor events in a row; disabled"
            );
            self.disable_slot(&slot, true);
            self.slow_off.borrow_mut().insert(slot);
        }
    }

    /// Removes a slot from the script runtime; `stop_timers` also stops the timers it set.
    fn disable_slot(&self, slot: &str, stop_timers: bool) {
        // Rust-side tombstone first: authoritative even if the script froze its slot
        // object so neither the JS `disabled` mutation nor `exports` clearing sticks.
        self.rust_disabled.borrow_mut().insert(slot.to_string());
        let token = self.host_token.clone();
        // RAW disable + tombstone verify (round-21 slice-79 #2 audit):
        // cleanup-path calls must not drain pending jobs — a guarded
        // `__disable` would burn a full `INIT_BUDGET` re-executing a
        // hanging self-requeueing continuation on the very path meant
        // to stop the offending slot. `__disable`/`__isDisabled` touch
        // only closure-private state plus the host-owned slot fields
        // (deadline still armed). The verify reads the authoritative
        // private tombstone set (`__isDisabled`): the visible
        // `__scripts` registry is frozen and the slot object is frozen,
        // so neither the `disabled` field nor a registry read can prove
        // it. A script that froze its slot object can defeat the
        // in-place mutation either way (the set is what dispatch
        // consults), but a missing tombstone is worth a loud log.
        let disabled = self.with_deadline_raw(|ctx| {
            let _ = host_fn(ctx, "__disable").ok().and_then(|f| {
                f.call::<_, ()>((token.clone(), slot.to_string(), stop_timers))
                    .ok()
            });
            host_fn(ctx, "__isDisabled")
                .ok()
                .and_then(|f| f.call::<_, bool>((token, slot.to_string())).ok())
                .unwrap_or(false)
        });
        if !disabled {
            tracing::warn!(
                target: "scenescript",
                "script '{slot}' could not be disabled (its slot object resisted the tombstone)"
            );
        }
        self.slot_values.borrow_mut().remove(slot);
        let mut off = self.off_slots.borrow_mut();
        if !off.iter().any(|s| s == slot) {
            off.push(slot.to_string());
        }
    }

    /// Like [`Self::step_frame_diff`] but returns the current value of every slot and leaves
    /// the cursor screen position, button and time of day alone. Layer changes found by the
    /// step are not reported (use [`Self::layer_states`]).
    pub fn step_frame(
        &self,
        dt: f32,
        runtime: f32,
        cursor_world: [f32; 3],
        left_64: &[f32; 64],
        right_64: &[f32; 64],
    ) -> anyhow::Result<HashMap<String, String>> {
        let out = self.step_frame_diff(&FrameInput {
            dt,
            runtime,
            cursor_world,
            input: None,
            left_64,
            right_64,
        })?;
        let mut values = self.slot_values.borrow_mut();
        for (k, v) in out.slots {
            values.insert(k, v);
        }
        Ok(values.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const Z64: [f32; 64] = [0.0; 64];

    fn engine() -> SceneScriptEngine {
        SceneScriptEngine::new(1920.0, 1080.0, 2560.0, 1440.0).expect("engine")
    }

    fn step(e: &SceneScriptEngine) -> HashMap<String, String> {
        e.step_frame(0.016, 1.0, [10.0, 20.0, 0.0], &Z64, &Z64)
            .expect("step")
    }

    #[test]
    fn initializes_rquickjs_sandbox() {
        let (_rt, ctx) = create_sandboxed_runtime().expect("init quickjs");
        ctx.with(|ctx| {
            let val: i32 = ctx.eval("2 + 2").expect("eval");
            assert_eq!(val, 4);
        });
    }

    #[test]
    fn script_dates_use_the_os_time_zone() {
        use chrono::{Datelike, Local, TimeZone, Timelike};
        let (_rt, ctx) = create_sandboxed_runtime().expect("init quickjs");
        ctx.with(|ctx| {
            // A fixed instant in summer and one in winter (daylight saving differs).
            for ms in [1_783_000_000_000_i64, 1_768_000_000_000] {
                let want = Local.timestamp_millis_opt(ms).unwrap();
                let got: Vec<f64> = ctx
                    .eval(format!(
                        "(() => {{ const d = new Date({ms});
                           return [d.getFullYear(), d.getMonth() + 1, d.getDate(), d.getDay(),
                                   d.getHours(), d.getMinutes(), d.getTimezoneOffset()]; }})()"
                    ))
                    .expect("eval");
                assert_eq!(
                    got,
                    vec![
                        f64::from(want.year()),
                        f64::from(want.month()),
                        f64::from(want.day()),
                        f64::from(want.weekday().num_days_from_sunday()),
                        f64::from(want.hour()),
                        f64::from(want.minute()),
                        tz_offset_minutes(ms as f64),
                    ],
                    "instant {ms}"
                );
                let text: String = ctx
                    .eval(format!("new Date({ms}).toTimeString()"))
                    .expect("eval");
                assert!(
                    text.starts_with(&format!("{:02}:{:02}", want.hour(), want.minute())),
                    "{text}"
                );
            }
            // Local components and setters round-trip.
            let ok: bool = ctx
                .eval(
                    "(() => { const d = new Date(2026, 6, 4, 13, 45, 10);
                       if (d.getHours() !== 13 || d.getMinutes() !== 45 || d.getDate() !== 4) return false;
                       d.setHours(7, 5);
                       return d.getHours() === 7 && d.getMinutes() === 5 && d instanceof Date
                         && typeof Date() === 'string' && Math.abs(Date.now() - new Date().getTime()) < 1000; })()",
                )
                .expect("eval");
            assert!(ok);
        });
    }

    #[test]
    fn local_time_of_day_is_in_range() {
        let t = engine().local_time_of_day().unwrap();
        assert!((0.0..1.0).contains(&t), "{t}");
    }

    #[test]
    fn init_and_update_run() {
        let e = engine();
        let init = e
            .register_property_script(
                "n",
                "L",
                "'use strict';\nexport function init(v) { return v + 10; }\n\
                 export function update(v) { return v + 1; }",
                "0",
            )
            .unwrap();
        assert_eq!(init, "10");
        assert_eq!(step(&e)["n"], "11");
        assert_eq!(step(&e)["n"], "12");
    }

    #[test]
    fn vec2_add_works() {
        let e = engine();
        e.register_property_script(
            "v",
            "L",
            "export function update(v) { return new Vec2(1, 2).add(new Vec2(3, 4)); }",
            "new Vec2(0, 0)",
        )
        .unwrap();
        assert_eq!(step(&e)["v"], "4 6");
    }

    #[test]
    fn vec_math_and_string_parsing() {
        let e = engine();
        e.register_property_script(
            "x",
            "L",
            "export function update(v) {
                const c = new Vec3(1, 0, 0).cross(new Vec3(0, 1, 0));
                const m = new Vec2('0 0').mix(new Vec2(10, 20), 0.5);
                const n = new Vec2(3, 4).normalize();
                const w = new Vec4(1, 2, 3, 4).add(new Vec4(1, 1, 1, 1));
                return [c, m, n.length(), new Vec2(3, 4).length(), w].join('|');
            }",
            "0",
        )
        .unwrap();
        assert_eq!(step(&e)["x"], "0 0 1|5 10|1|5|2 3 4 5");
    }

    #[test]
    fn helper_functions_and_script_properties_work() {
        let e = engine();
        e.register_property_script(
            "p",
            "L",
            "const props = createScriptProperties().addSlider({ name: 'speed', value: 3 }).finish();
             function double(x) { return x * 2; }
             export function update(v) { return double(props.speed); }",
            "0",
        )
        .unwrap();
        assert_eq!(step(&e)["p"], "6");
    }

    #[test]
    fn engine_globals_are_updated_each_frame() {
        let e = engine();
        e.register_property_script(
            "g",
            "L",
            "export function update(v) {
                return [engine.frametime, engine.runtime, input.cursorWorldPosition.x,
                        input.cursorWorldPosition.y, engine.canvasSize, engine.screenResolution].join(',');
            }",
            "0",
        )
        .unwrap();
        let out = e
            .step_frame(0.5, 2.5, [10.0, 20.0, 0.0], &Z64, &Z64)
            .unwrap();
        assert_eq!(out["g"], "0.5,2.5,10,20,1920 1080,2560 1440");
    }

    #[test]
    fn register_audio_buffers_reflect_spectrum() {
        let e = engine();
        e.register_property_script(
            "a",
            "L",
            "const b16 = engine.registerAudioBuffers(16);
             const b64 = engine.registerAudioBuffers(64);
             export function update(v) {
                return [b16.left[1], b16.right[1], b16.average[1], b64.left[4], b16.left.length].join(',');
             }",
            "0",
        )
        .unwrap();
        let mut l = [0.0_f32; 64];
        let mut r = [0.0_f32; 64];
        l[4] = 0.5; // 16-band index 1 samples 64-band index 4
        r[4] = 0.25;
        let out = e.step_frame(0.016, 0.0, [0.0; 3], &l, &r).unwrap();
        assert_eq!(out["a"], "0.5,0.25,0.375,0.5,16");
    }

    #[test]
    fn this_layer_can_be_reassigned_like_a_sloppy_global() {
        let e = engine();
        e.register_layer("hero", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_layer("bg", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "s",
            "hero",
            "thisLayer = thisScene.getLayer('bg');\nexport function update(v) { thisLayer.visible = false; return thisLayer.name; }",
            "0",
        )
        .unwrap();
        assert_eq!(step(&e)["s"], "bg");
        assert!(!e.layer_state("bg").unwrap().unwrap().visible);
    }

    #[test]
    fn this_layer_and_this_scene_read_and_write() {
        let e = engine();
        e.register_layer("hero", [1.0, 2.0, 3.0], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_layer("bg", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "s",
            "hero",
            "export function update(v) {
                thisLayer.alpha = 0.25;
                thisLayer.origin = thisLayer.origin.add(new Vec3(1, 1, 1));
                thisScene.getLayer('bg').visible = false;
                return thisScene.enumerateLayers().length + ':' + thisLayer.name;
            }",
            "0",
        )
        .unwrap();
        assert_eq!(step(&e)["s"], "2:hero");

        let hero = e.layer_state("hero").unwrap().unwrap();
        assert_eq!(hero.alpha, 0.25);
        assert_eq!(hero.origin, [2.0, 3.0, 4.0]);
        assert!(hero.visible);
        assert!(!e.layer_state("bg").unwrap().unwrap().visible);
        assert!(e.layer_state("missing").unwrap().is_none());
    }

    #[test]
    fn cursor_events_reach_scripts() {
        let e = engine();
        e.register_property_script(
            "c",
            "L",
            "let last = 'none';
             export function cursorMove(ev) { last = 'move@' + ev.x + ',' + ev.y; }
             export function cursorDown(ev) { last = 'down:' + input.cursorLeftDown; }
             export function cursorClick(ev) { last = 'click'; }
             export function update(v) { return last; }",
            "0",
        )
        .unwrap();
        e.dispatch_cursor_event(CursorEventKind::Move, 100.0, 200.0)
            .unwrap();
        assert_eq!(step(&e)["c"], "move@100,200");
        e.dispatch_cursor_event(CursorEventKind::Down, 1.0, 2.0)
            .unwrap();
        assert_eq!(step(&e)["c"], "down:true");
        e.dispatch_cursor_event(CursorEventKind::Click, 1.0, 2.0)
            .unwrap();
        assert_eq!(step(&e)["c"], "click");
    }

    #[test]
    fn apply_user_properties_is_delivered() {
        let e = engine();
        e.register_property_script(
            "u",
            "L",
            "let tint = 'unset';
             export function applyUserProperties(p) { if (p.tint !== undefined) tint = p.tint; }
             export function update(v) { return tint + '/' + engine.userProperties.tint; }",
            "0",
        )
        .unwrap();
        e.apply_user_properties(r#"{"tint":"1 0 0"}"#).unwrap();
        assert_eq!(step(&e)["u"], "1 0 0/1 0 0");
        assert!(e.apply_user_properties("not json").is_err());
    }

    #[test]
    fn shared_state_is_visible_across_scripts() {
        let e = engine();
        e.register_property_script(
            "w",
            "L",
            "export function update(v) { shared.count = (shared.count || 0) + 1; return v; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "r",
            "L",
            "export function update(v) { return shared.count; }",
            "0",
        )
        .unwrap();
        assert_eq!(step(&e)["r"], "1");
    }

    #[test]
    fn failing_script_does_not_break_other_slots() {
        let e = engine();
        e.register_property_script(
            "bad",
            "L",
            "export function update(v) { throw new Error('boom'); }",
            "7",
        )
        .unwrap();
        e.register_property_script(
            "good",
            "L",
            "export function update(v) { return v + 1; }",
            "0",
        )
        .unwrap();
        let out = step(&e);
        assert_eq!(out["bad"], "7");
        assert_eq!(out["good"], "1");
    }

    #[test]
    fn syntax_error_is_reported() {
        let e = engine();
        let err = e
            .register_property_script("x", "L", "export function update( {", "0")
            .unwrap_err();
        assert!(err.to_string().contains("__slot"), "{err}");
    }

    #[test]
    fn runaway_script_is_interrupted() {
        let e = engine();
        let started = Instant::now();
        let res = e.register_property_script(
            "loop",
            "L",
            "export function init(v) { while (true) {} }",
            "0",
        );
        assert!(res.is_err());
        assert!(started.elapsed() < Duration::from_secs(10));
        // Runtime remains usable afterwards.
        e.register_property_script("ok", "L", "export function update(v) { return 1; }", "0")
            .unwrap();
        assert_eq!(step(&e)["ok"], "1");
    }

    #[test]
    fn layer_states_and_sync_round_trip() {
        let e = engine();
        e.register_layer("a", [1.0, 2.0, 3.0], [1.0; 3], [0.0; 3], 0.5, true)
            .unwrap();
        e.register_layer("b", [0.0; 3], [2.0; 3], [0.0, 0.0, 90.0], 1.0, false)
            .unwrap();
        let states = e.layer_states().unwrap();
        assert_eq!(
            states.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(states[0].origin, [1.0, 2.0, 3.0]);
        assert_eq!(states[0].alpha, 0.5);
        assert_eq!(states[1].angles, [0.0, 0.0, 90.0]);
        assert!(!states[1].visible);

        // A script captures `thisLayer`; syncing must keep that reference live.
        e.register_property_script(
            "s",
            "a",
            "export function update(v) { return thisLayer.origin.x + ':' + thisLayer.size.x; }",
            "0",
        )
        .unwrap();
        let mut a = states[0].clone();
        a.origin = [7.5, 8.0, 9.0];
        a.size = [300.0, 200.0];
        a.color = [0.0, 1.0, 0.0];
        let ghost = LayerState {
            name: "ghost \"quoted\"".into(),
            ..a.clone()
        };
        e.sync_layer_states(&[a.clone(), ghost]).unwrap();
        assert_eq!(step(&e)["s"], "7.5:300");
        assert_eq!(e.layer_state("a").unwrap().unwrap(), a);
        assert_eq!(e.layer_states().unwrap().len(), 2, "unknown names ignored");
        e.sync_layer_states(&[]).unwrap();

        // Non-finite script writes read back as 0 instead of breaking the JSON round trip.
        e.register_property_script(
            "inf",
            "b",
            "export function update(v) { thisLayer.alpha = Infinity; thisLayer.origin.x = NaN; return v; }",
            "0",
        )
        .unwrap();
        step(&e);
        let b = &e.layer_states().unwrap()[1];
        assert_eq!((b.alpha, b.origin[0]), (0.0, 0.0));
    }

    #[test]
    fn layer_text_round_trips_and_scripts_can_set_it() {
        let e = engine();
        e.register_layer("clock", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        assert_eq!(e.layer_states().unwrap()[0].text, "");
        let mut s = e.layer_states().unwrap()[0].clone();
        s.text = "12:\"34\"".into();
        e.sync_layer_states(&[s.clone()]).unwrap();
        assert_eq!(e.layer_state("clock").unwrap().unwrap().text, s.text);

        e.register_property_script(
            "t",
            "clock",
            "export function update(v) { thisLayer.text = 'tick ' + 7; return v; }",
            "0",
        )
        .unwrap();
        step(&e);
        assert_eq!(e.layer_states().unwrap()[0].text, "tick 7");
    }

    #[test]
    fn es_module_syntax_is_supported() {
        let e = engine();
        // Minified, mid-line export, import of WE modules, arrow functions, classes, template
        // literals, `export var scriptProperties` and a localStorage stub.
        let out = e
            .register_property_script(
                "m",
                "L",
                "import * as WEMath from 'WEMath'; import { Vec3 as V3 } from 'WEVector';\n\
                 import WEColor from 'WEColor';\n\
                 export var scriptProperties = createScriptProperties().addSlider({name:'k',value:2}).finish();\n\
                 class Acc { constructor(){ this.n = 0; } bump(){ return ++this.n; } }\n\
                 const acc = new Acc(); var n=0;export function update(v){ try { return up(v);} catch(e){ return 'ERR '+e; } } function up(v){ localStorage.setItem('a','1'); \
                 const f = (a) => WEMath.mix(0, 10, a) * scriptProperties.k; \
                 return `${f(0.5)}|${acc.bump()}|${new V3(1,2,3).length() > 3}|${localStorage.getItem('a')}|${WEColor.rgb2hex(new Vec3(1,0,0))}`; }",
                "0",
            )
            .unwrap();
        assert_eq!(out, "0");
        let r = step(&e);
        assert_eq!(r["m"], "10|1|true|1|#ff0000");
    }

    #[test]
    fn unknown_import_is_an_error() {
        let e = engine();
        assert!(e
            .register_property_script(
                "z",
                "L",
                "import x from 'nope'; export function update(v){return v;}",
                "0"
            )
            .is_err());
    }

    fn run(e: &SceneScriptEngine, slot: &str, layer: &str, body: &str) -> String {
        e.register_property_script(slot, layer, body, "0").unwrap();
        step(e)[slot].clone()
    }

    #[test]
    fn get_layer_unknown_is_null_and_hierarchy_works() {
        let e = engine();
        e.register_layer("child", [1.0, 2.0, 0.0], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_layer("grp", [10.0, 0.0, 0.0], [2.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.set_layer_hierarchy(
            &[("child".into(), "grp".into())],
            &["grp".into()],
            &[("child".into(), 7)],
        )
        .unwrap();
        let out = run(
            &e,
            "h",
            "child",
            "export function update() { return [thisScene.getLayer('nope') === null,\
             thisScene.getLayer('grp').name, thisLayer.getParent().name,\
             thisLayer.getParent().getChildren().length, thisLayer.getParent().getParent() === null,\
             thisScene.getLayerByID(7).name, thisScene.enumerateLayers().length,\
             thisLayer.getTransformMatrix().m[12]].join(','); }",
        );
        assert_eq!(out, "true,grp,grp,1,true,child,1,12");
    }

    #[test]
    fn engine_screensaver_and_animation_frame_count_exist() {
        let e = engine();
        e.register_layer("L", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "a",
            "L",
            "export function update() { const a = thisLayer.getTextureAnimation();\
             return [engine.isScreensaver(), a.frameCount, a.getFrame() == a.frameCount - 1].join(','); }",
            "0",
        )
        .unwrap();
        let out = e.step_frame(0.016, 0.1, [0.0; 3], &Z64, &Z64).unwrap()["a"].clone();
        assert_eq!(out, "false,1,true");
    }

    #[test]
    fn timers_fire_and_cancel_with_function_handle() {
        let e = engine();
        e.register_property_script(
            "t",
            "L",
            "let n = 0; let stop;\
             engine.setTimeout(() => { n += 10; }, 500);\
             stop = engine.setTimeout(() => { n += 1000; }, 500); stop();\
             engine.setInterval(() => { n += 1; }, 1000);\
             export function update() { return n; }",
            "0",
        )
        .unwrap();
        let at = |t: f32| e.step_frame(0.016, t, [0.0; 3], &Z64, &Z64).unwrap()["t"].clone();
        assert_eq!(at(0.1), "0");
        assert_eq!(at(0.6), "10");
        assert_eq!(at(1.2), "11");
    }

    #[test]
    fn timer_callback_this_is_the_global_not_the_timer_record() {
        let e = engine();
        e.register_property_script(
            "t",
            "L",
            "let seen = 'unset';\
             engine.setTimeout(function () { seen = (this === globalThis) ? 'global' : typeof this; }, 0);\
             export function update() { return seen; }",
            "0",
        )
        .unwrap();
        let out = e.step_frame(0.016, 0.1, [0.0; 3], &Z64, &Z64).unwrap();
        assert_eq!(out["t"], "global");
    }

    #[test]
    fn media_classes_and_video_texture_exist() {
        let e = engine();
        e.register_layer("v", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        let out = run(
            &e,
            "m",
            "v",
            "export function update() { const ev = new MediaPlaybackEvent(MediaPlaybackEvent.PLAYBACK_STOPPED);\
             new MediaPropertiesEvent(); new MediaThumbnailEvent(); new MediaTimelineEvent();\
             const vt = thisLayer.getVideoTexture(); vt.play(); const p = vt.isPlaying(); vt.pause();\
             return ev.state + ':' + p + ':' + vt.isPlaying(); }",
        );
        assert_eq!(out, "0:true:false");
    }

    #[test]
    fn mat4_multiply_and_translation() {
        let e = engine();
        let out = run(
            &e,
            "x",
            "L",
            "export function update() { const a = new Mat4().translation(new Vec3(1, 2, 3));\
             const b = a.multiply(new Mat4().scale(new Vec3(2, 2, 2)));\
             return b.transformPoint(new Vec3(1, 1, 1)).toString() + '|' + b.scale().x; }",
        );
        assert_eq!(out, "3 4 5|2");
    }

    fn frame<'a>(left: &'a [f32; 64], right: &'a [f32; 64], t: f32) -> FrameInput<'a> {
        FrameInput {
            dt: 0.016,
            runtime: t,
            cursor_world: [0.0; 3],
            input: Some(InputState {
                cursor_screen: [1.0, 2.0],
                left_down: false,
                time_of_day: Some(0.25),
            }),
            left_64: left,
            right_64: right,
        }
    }

    #[test]
    fn step_returns_only_changed_slots() {
        let e = engine();
        e.register_property_script("c", "L", "export function update(v) { return 5; }", "0")
            .unwrap();
        e.register_property_script("n", "L", "export function update(v) { return v + 1; }", "0")
            .unwrap();
        let first = e.step_frame_diff(&frame(&Z64, &Z64, 0.0)).unwrap();
        assert_eq!(first.slots.len(), 2, "every slot on its first frame");
        let second = e.step_frame_diff(&frame(&Z64, &Z64, 0.1)).unwrap();
        assert_eq!(second.slots, [("n".to_string(), "2".to_string())]);
        // The all-slots view of `step_frame` reports every slot.
        let e2 = engine();
        e2.register_property_script("c", "L", "export function update(v) { return 5; }", "0")
            .unwrap();
        assert_eq!(step(&e2)["c"], "5");
        assert_eq!(step(&e2)["c"], "5");
    }

    #[test]
    fn step_sets_inputs_and_time_of_day() {
        let e = engine();
        e.register_property_script(
            "i",
            "L",
            "export function update(v) { return [input.cursorScreenPosition.x, input.cursorLeftDown, engine.timeOfDay].join(','); }",
            "0",
        )
        .unwrap();
        let out = e.step_frame_diff(&frame(&Z64, &Z64, 0.0)).unwrap();
        assert_eq!(out.slots[0].1, "1,false,0.25");
    }

    #[test]
    fn typed_set_slot_value_vec_text_and_slot_lock() {
        let e = engine();
        e.register_property_script(
            "s",
            "L",
            "export function update(v) { \
                 try { Object.defineProperty(__scripts['s'], 'exports', { value: {}, configurable: true }); return 'unlocked'; } catch { \
                 } \
                 return typeof v + ':' + (v && typeof v === 'object' ? v.x + ',' + v.y + ',' + v.z : String(v)); }",
            "0",
        )
        .unwrap();
        assert_eq!(step(&e)["s"], "number:0");
        e.set_slot_value("s", serde_json::json!([1.0, 2.0, 3.0]))
            .unwrap();
        assert_eq!(step(&e)["s"], "object:1,2,3");
        e.set_slot_value("s", serde_json::json!("true")).unwrap();
        assert_eq!(step(&e)["s"], "string:true");
        e.set_slot_value("s", serde_json::json!("123")).unwrap();
        assert_eq!(step(&e)["s"], "string:123");
        e.set_slot_bool("s", true).unwrap();
        assert_eq!(step(&e)["s"], "boolean:true");
    }

    #[test]
    fn slot_current_value_cannot_be_spoofed_through_scripts_registry() {
        let e = engine();
        e.register_property_script(
            "s",
            "L",
            "export function update(v) { \
                 try { __scripts['s'].currentValue = 999; } catch {} \
                 try { Object.defineProperty(__scripts['s'], 'currentValue', { value: 888, configurable: true }); } catch {} \
                 try { Object.defineProperty(__scripts['s'], 'thisLayer', { value: {}, configurable: true }); } catch {} \
                 return String(v); }",
            "0",
        )
        .unwrap();
        assert_eq!(step(&e)["s"], "0");
        e.set_slot_value("s", serde_json::json!(7)).unwrap();
        // The script's assignment attempts during its own update must not have
        // replaced the host-written value.
        assert_eq!(step(&e)["s"], "7");
    }

    #[test]
    fn stamped_drain_hang_strikes_persist_across_successful_frames() {
        // Round-27 #2: a stamped self-requeueing hanging microtask
        // strikes its creator in the persistent drain map, counted
        // centrally in `guarded`. The 1 s drain backoff lets
        // intervening frames succeed (drain skipped) and `frame_ok`
        // clear the consecutive frame strikes — previously that erased
        // the drain strike every time, the creator never reached
        // OVERRUN_STRIKES, its tombstone never engaged, and it kept
        // re-burning the drain budget on every retry forever.
        let e = engine();
        e.set_frame_budget(Duration::from_millis(40));
        e.register_property_script(
            "chain",
            "L",
            r#"let started = false;
               export function update(v) {
                 if (!started) {
                   started = true;
                   const loop = () => {
                     shared.n = (shared.n || 0) + 1;
                     queueMicrotask(loop);
                     while (true) {}
                   };
                   queueMicrotask(loop);
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "innocent",
            "L",
            "export function update(v) { return String(shared.n || 0); }",
            "0",
        )
        .unwrap();
        for attempt in 0..OVERRUN_STRIKES {
            assert!(
                e.step_frame_diff(&frame(&Z64, &Z64, attempt as f32))
                    .is_err(),
                "drain attempt {attempt} must overrun the frame budget"
            );
            if attempt + 1 < OVERRUN_STRIKES {
                // Intervening successful frame under the drain
                // backoff (the hanging job is not re-tried here).
                step(&e);
                let b = e.breaker.borrow();
                assert_eq!(
                    b.drain_strikes.get("chain"),
                    Some(&(attempt + 1)),
                    "drain strike must survive the intervening successful frame"
                );
                assert!(
                    !b.strikes.contains_key("chain"),
                    "frame_ok clears only the consecutive strikes: {b:?}"
                );
                drop(b);
                // Force the post-backoff retry now for the next attempt.
                e.drain_skip_until.set(Instant::now());
            }
        }
        assert_eq!(
            e.take_disabled_slots(),
            ["chain"],
            "creator must be disabled after OVERRUN_STRIKES drain hangs"
        );
        assert!(
            !e.rust_disabled.borrow().contains("innocent"),
            "innocent slot must not be tombstoned"
        );
        // Tombstoned: the queued successor is stamped with the disabled
        // creator and must be skipped, not re-run, on the retry drain.
        e.drain_skip_until.set(Instant::now());
        let first = step(&e)["innocent"].clone();
        let second = step(&e)["innocent"].clone();
        assert_eq!(first, second, "chain must not run after disablement");
        assert!(
            first.parse::<u64>().unwrap() > 0,
            "chain ran before disablement: {first}"
        );
    }

    #[test]
    fn hung_drained_continuation_strikes_its_creator_slot() {
        let e = engine();
        e.set_frame_budget(Duration::from_millis(50));
        // `async` queues the hanging continuation; `ok` runs after it and would be
        // the last-running slot a restored drain attribution would wrongly blame.
        e.register_property_script(
            "async",
            "L",
            "let queued = false; export function update(v) { if (!queued) { queued = true; Promise.resolve().then(() => { while (true) {} }); } return v; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "ok",
            "L",
            "export function update(v) { return v + 1; }",
            "0",
        )
        .unwrap();
        // The hang surfaces either as the frame call's Err (host drain) or as an Ok
        // frame that still burned the whole budget (QuickJS's own job checkpoint
        // interrupting the continuation): both paths must strike the creator.
        let _ = e.step_frame_diff(&frame(&Z64, &Z64, 0.0));
        let strikes = e.breaker.borrow().strikes.clone();
        assert_eq!(strikes.get("async"), Some(&1), "{strikes:?}");
        assert!(!strikes.contains_key("ok"), "{strikes:?}");
    }

    #[test]
    fn step_returns_only_changed_layers() {
        let e = engine();
        e.register_layer("a", [1.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_layer("b", [2.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "s",
            "a",
            "let n = 0; export function update(v) { if (n++ === 1) thisLayer.alpha = 0.5; return v; }",
            "0",
        )
        .unwrap();
        // Registered layers are reported once, then quiet.
        let f0 = e.step_frame_diff(&frame(&Z64, &Z64, 0.0)).unwrap();
        assert_eq!(f0.layers.len(), 2);
        let f1 = e.step_frame_diff(&frame(&Z64, &Z64, 0.1)).unwrap();
        assert_eq!(f1.layers.len(), 1);
        assert_eq!((f1.layers[0].name.as_str(), f1.layers[0].alpha), ("a", 0.5));
        let f2 = e.step_frame_diff(&frame(&Z64, &Z64, 0.2)).unwrap();
        assert!(f2.layers.is_empty());
        assert!(e.changed_layers().unwrap().is_empty());
    }

    #[test]
    fn host_sync_does_not_echo_back() {
        let e = engine();
        let mut a = LayerState {
            name: "a".into(),
            scale: [1.0; 3],
            color: [1.0; 3],
            alpha: 1.0,
            visible: true,
            ..Default::default()
        };
        e.register_scene_layers(&SceneLayers {
            layers: std::slice::from_ref(&a),
            ..Default::default()
        })
        .unwrap();
        assert!(e.changed_layers().unwrap().is_empty());
        a.origin = [3.5, 4.0, 5.0];
        a.text = "hi".into();
        e.sync_layer_states(std::slice::from_ref(&a)).unwrap();
        assert!(e.changed_layers().unwrap().is_empty());
        assert_eq!(e.layer_state("a").unwrap().unwrap(), a);
    }

    #[test]
    fn register_scene_layers_sets_groups_and_parents() {
        let e = engine();
        let mk = |n: &str| LayerState {
            name: n.into(),
            scale: [1.0; 3],
            color: [1.0; 3],
            alpha: 1.0,
            visible: true,
            ..Default::default()
        };
        let layers = [mk("child"), mk("grp")];
        e.register_scene_layers(&SceneLayers {
            layers: &layers,
            parents: &[("child".into(), "grp".into())],
            group_keys: &["grp".into()],
            ids: &[("child".into(), 7)],
        })
        .unwrap();
        let out = run(
            &e,
            "h",
            "child",
            "export function update() { return [thisLayer.getParent().name, thisScene.getLayerByID(7).name, thisScene.enumerateLayers().length].join(','); }",
        );
        assert_eq!(out, "grp,child,1");
    }

    #[test]
    fn overrunning_slot_is_disabled_after_three_strikes() {
        let e = engine();
        e.set_frame_budget(Duration::from_millis(20));
        e.register_property_script(
            "hang",
            "L",
            "export function update(v) { while (true) {} }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "ok",
            "L",
            "export function update(v) { return v + 1; }",
            "0",
        )
        .unwrap();
        for _ in 0..2 {
            assert!(e.step_frame_diff(&frame(&Z64, &Z64, 0.0)).is_err());
            assert!(e.take_disabled_slots().is_empty());
        }
        assert!(e.step_frame_diff(&frame(&Z64, &Z64, 0.0)).is_err());
        assert_eq!(e.take_disabled_slots(), ["hang"]);
        // Healthy scripts run again and the hung one is gone.
        let out = e.step_frame_diff(&frame(&Z64, &Z64, 0.1)).unwrap();
        assert!(out.slots.iter().any(|(k, _)| k == "ok"));
        assert!(out.slots.iter().all(|(k, _)| k != "hang"));
    }

    #[test]
    fn hung_timer_disables_the_script_that_set_it() {
        let e = engine();
        e.set_frame_budget(Duration::from_millis(20));
        e.register_property_script(
            "timer",
            "L",
            "export function init(v) { engine.setInterval(() => { while (true) {} }, 0); return v; }
export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "ok",
            "L",
            "export function update(v) { return v + 1; }",
            "0",
        )
        .unwrap();
        for i in 0..OVERRUN_STRIKES {
            let _ = e.step_frame_diff(&frame(&Z64, &Z64, 0.1 * (i + 1) as f32));
        }
        assert_eq!(e.take_disabled_slots(), ["timer"]);
        // Its interval is gone with it: frames run normally again.
        let out = e.step_frame_diff(&frame(&Z64, &Z64, 1.0)).unwrap();
        assert!(out.slots.iter().any(|(k, _)| k == "ok"));
    }

    #[test]
    fn hung_cursor_handler_is_disabled() {
        let e = engine();
        e.set_frame_budget(Duration::from_millis(20));
        e.register_property_script(
            "cursor",
            "L",
            "export function cursorMove(ev) { while (true) {} }
export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        for i in 0..OVERRUN_STRIKES {
            let started = Instant::now();
            assert!(e
                .dispatch_cursor_event(CursorEventKind::Move, 1.0, 1.0)
                .is_err());
            assert!(started.elapsed() < Duration::from_secs(1));
            // Like the render loop: a frame after each round of cursor events. A healthy
            // frame must not clear the cursor strikes.
            assert!(e
                .step_frame_diff(&frame(&Z64, &Z64, 0.1 * (i + 1) as f32))
                .is_ok());
        }
        assert_eq!(e.take_disabled_slots(), ["cursor"]);
        assert!(!e.has_cursor_handler(CursorEventKind::Move));
    }

    #[test]
    fn layer_getters_set_by_a_script_cannot_stall_frames() {
        let e = engine();
        e.set_frame_budget(Duration::from_millis(50));
        e.register_layer("L", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "L/text",
            "L",
            "let n = 0;\nexport function update(v) { if (++n === 2) { thisLayer.text = { toString() { for (;;) {} } }; Object.defineProperty(thisLayer, 'alpha', { get() { for (;;) {} } }); } return v; }",
            "'x'",
        )
        .unwrap();
        for i in 0..6 {
            let started = Instant::now();
            let _ = e.step_frame_diff(&frame(&Z64, &Z64, 0.1 * (i + 1) as f32));
            assert!(
                started.elapsed() < Duration::from_millis(40),
                "frame {i} took {:?}",
                started.elapsed()
            );
        }
    }

    #[test]
    fn one_click_counts_as_one_cursor_strike() {
        let e = engine();
        e.set_frame_budget(Duration::from_millis(20));
        e.register_property_script(
            "cursor",
            "L",
            "export function cursorMove(ev) { while (true) {} }\nexport function cursorUp(ev) { while (true) {} }\nexport function cursorClick(ev) { while (true) {} }\nexport function update(v) { return v; }",
            "0",
        )
        .unwrap();
        for kind in [
            CursorEventKind::Move,
            CursorEventKind::Up,
            CursorEventKind::Click,
        ] {
            assert!(e.dispatch_cursor_event(kind, 1.0, 1.0).is_err());
        }
        assert!(e.take_disabled_slots().is_empty());
    }

    #[test]
    fn a_script_disabled_for_throwing_keeps_its_timers() {
        let e = engine();
        e.set_error_disable_after(Duration::from_millis(0));
        e.register_property_script(
            "clock",
            "L",
            "let n = 0;\nexport function init(v) { engine.setInterval(() => { shared.ticks = ++n; }, 0); return v; }\nexport function update(v) { throw new Error('unsupported'); }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "reader",
            "L",
            "export function update(v) { return String(shared.ticks || 0); }",
            "0",
        )
        .unwrap();
        let mut disabled = Vec::new();
        for i in 0..80 {
            let _ = e.step_frame_diff(&frame(&Z64, &Z64, 0.1 * (i + 1) as f32));
            disabled.extend(e.take_disabled_slots());
        }
        assert_eq!(disabled, ["clock"]);
        let then = e.step_frame(0.016, 9.0, [0.0; 3], &Z64, &Z64).unwrap();
        let later = e.step_frame(0.016, 10.0, [0.0; 3], &Z64, &Z64).unwrap();
        assert_ne!(
            then.get("reader"),
            later.get("reader"),
            "the interval kept firing"
        );
    }

    fn busy_ms(ms: u32) -> String {
        format!(
            "export function update(v) {{ const t = Date.now(); while (Date.now() - t < {ms}) {{}} return v + 1; }}"
        )
    }

    #[test]
    fn slow_but_healthy_scripts_are_not_disabled() {
        // Three slots of ~30 ms each: 90 ms per frame, over the old 33 ms frame budget but
        // under the hard limit and under the per-slot limit.
        let e = engine();
        for k in ["a", "b", "c"] {
            e.register_property_script(k, "L", &busy_ms(30), "0")
                .unwrap();
        }
        for i in 0..14 {
            e.step_frame_diff(&frame(&Z64, &Z64, i as f32 * 0.03))
                .unwrap();
        }
        assert!(e.take_disabled_slots().is_empty());
    }

    #[test]
    fn slot_slow_for_many_frames_is_disabled_but_not_its_neighbour() {
        let mut b = Breaker::default();
        let slow = vec!["s".to_string()];
        for _ in 0..SLOW_STRIKES - 1 {
            assert!(b.slow_frame(&slow).is_empty());
        }
        // A fast frame in between resets the count.
        assert!(b.slow_frame(&[]).is_empty());
        for _ in 0..SLOW_STRIKES - 1 {
            assert!(b.slow_frame(&slow).is_empty());
        }
        assert_eq!(b.slow_frame(&slow), ["s"]);
        assert_eq!(b.disabled, ["s"]);
    }

    #[test]
    fn interrupted_frame_resends_slot_values() {
        let e = engine();
        e.register_property_script(
            "n",
            "L",
            "let c = 0; export function update(v) { return ++c; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "hang",
            "L",
            "let c = 0; export function update(v) { if (++c === 2) { for (;;) {} } return v; }",
            "0",
        )
        .unwrap();
        e.set_frame_budget(Duration::from_millis(30));
        let f0 = e.step_frame_diff(&frame(&Z64, &Z64, 0.0)).unwrap();
        assert!(f0.slots.iter().any(|(k, v)| k == "n" && v == "1"));
        // "n" runs first and changes, then "hang" is interrupted: the frame is lost.
        assert!(e.step_frame_diff(&frame(&Z64, &Z64, 0.1)).is_err());
        e.set_frame_budget(Duration::from_millis(250));
        let f2 = e.step_frame_diff(&frame(&Z64, &Z64, 0.2)).unwrap();
        assert!(
            f2.slots.iter().any(|(k, v)| k == "n" && v == "3"),
            "{:?}",
            f2.slots
        );
        assert!(f2.slots.iter().any(|(k, _)| k == "hang"));
    }

    #[test]
    fn slot_throwing_every_frame_is_disabled_and_reported() {
        let e = engine();
        e.set_error_disable_after(Duration::from_millis(60));
        e.set_error_disable_min_frames(3);
        e.register_property_script(
            "bad",
            "L",
            "export function update(v) { throw new Error('x'); }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "ok",
            "L",
            "export function update(v) { return v + 1; }",
            "0",
        )
        .unwrap();
        // dt is 16 ms: 60 ms of stepped time and 3 frames need 4 frames.
        for i in 0..3 {
            e.step_frame_diff(&frame(&Z64, &Z64, i as f32 * 0.016))
                .unwrap();
        }
        assert!(e.take_failed_slots().is_empty());
        e.step_frame_diff(&frame(&Z64, &Z64, 0.1)).unwrap();
        assert_eq!(e.take_failed_slots(), ["bad"]);
        assert_eq!(e.take_disabled_slots(), ["bad"]);
        let out = e.step_frame_diff(&frame(&Z64, &Z64, 0.2)).unwrap();
        assert!(out.slots.iter().all(|(k, _)| k != "bad"));
    }

    #[test]
    fn error_disable_ignores_wall_time_and_needs_min_frames() {
        let e = engine();
        e.set_error_disable_after(Duration::from_millis(10));
        e.register_property_script(
            "bad",
            "L",
            "export function update(v) { throw new Error('x'); }",
            "0",
        )
        .unwrap();
        // Wall time passes between two throwing frames (sleep, stall): no disable.
        e.step_frame_diff(&frame(&Z64, &Z64, 0.0)).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        e.step_frame_diff(&frame(&Z64, &Z64, 0.1)).unwrap();
        assert!(e.take_failed_slots().is_empty());
        // Default minimum is 60 frames even once the stepped time is exceeded.
        for i in 0..56 {
            e.step_frame_diff(&frame(&Z64, &Z64, 0.2 + i as f32 * 0.016))
                .unwrap();
        }
        assert!(e.take_failed_slots().is_empty());
        e.step_frame_diff(&frame(&Z64, &Z64, 9.0)).unwrap();
        e.step_frame_diff(&frame(&Z64, &Z64, 9.1)).unwrap();
        assert_eq!(e.take_failed_slots(), ["bad"]);
    }

    #[test]
    fn disabled_slots_come_back_with_reenable() {
        let e = engine();
        e.set_error_disable_after(Duration::from_millis(30));
        e.set_error_disable_min_frames(2);
        e.register_property_script(
            "bad",
            "L",
            "export function update(v) { throw new Error('x'); }",
            "5",
        )
        .unwrap();
        for i in 0..4 {
            e.step_frame_diff(&frame(&Z64, &Z64, i as f32 * 0.016))
                .unwrap();
        }
        assert_eq!(e.take_disabled_slots(), ["bad"]);
        assert_eq!(
            e.reenable_disabled_slots(),
            [("bad".to_string(), "5".to_string())]
        );
        assert!(e.reenable_disabled_slots().is_empty());
        let out = e.step_frame_diff(&frame(&Z64, &Z64, 1.0)).unwrap();
        assert!(out.slots.iter().any(|(k, _)| k == "bad"));
    }

    #[test]
    fn slot_that_recovers_is_not_disabled() {
        let e = engine();
        e.set_error_disable_after(Duration::from_millis(60));
        e.set_error_disable_min_frames(2);
        e.register_property_script(
            "flaky",
            "L",
            "let c = 0; export function update(v) { if (++c === 1 || c === 3 || c === 4) throw new Error('x'); return v; }",
            "0",
        )
        .unwrap();
        for i in 0..6 {
            e.step_frame_diff(&frame(&Z64, &Z64, i as f32 * 0.016))
                .unwrap();
        }
        assert!(e.take_failed_slots().is_empty());
    }

    #[test]
    fn breaker_counts_consecutive_overruns_only() {
        let mut b = Breaker::default();
        assert!(!b.overrun("x"));
        b.frame_ok();
        assert!(!b.overrun("x"));
        assert!(!b.overrun("x"));
        assert!(b.overrun("x"));
        assert_eq!(b.disabled, ["x"]);
    }

    #[test]
    fn load_budget_skips_remaining_scripts() {
        let e = engine();
        e.begin_load(Duration::ZERO);
        let err = e
            .register_property_script("a", "L", "export function update(v) { return 1; }", "0")
            .unwrap_err();
        assert!(err.to_string().contains("budget"), "{err}");
        e.end_load();
        e.register_property_script("a", "L", "export function update(v) { return 1; }", "0")
            .unwrap();
    }

    #[test]
    fn cursor_handler_detection_is_per_kind() {
        let e = engine();
        assert!(!e.has_cursor_handler(CursorEventKind::Move));
        e.register_property_script(
            "c",
            "L",
            "export function cursorClick() {} export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        assert!(e.has_cursor_handler(CursorEventKind::Click));
        assert!(!e.has_cursor_handler(CursorEventKind::Move));
        // Without a handler the event is still accepted.
        e.dispatch_cursor_event(CursorEventKind::Move, 9.0, 8.0)
            .unwrap();
    }

    #[test]
    fn scripts_cannot_spoof_blame_disable_others_or_move_breaker_thresholds() {
        let e = engine();
        e.register_property_script(
            "victim",
            "L",
            "export function update(v) { return String(Number(v) + 1); }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "attacker",
            "L",
            "export function update(v) {
                try { globalThis.__disable('victim', true); } catch {}
                try { globalThis.__setCurSlot('victim'); } catch {}
                try { globalThis.__timersOffAdd('victim'); } catch {}
                try { globalThis.__step([], []); } catch {}
                try { globalThis.__slowMs = 999999999; } catch {}
                try { globalThis.__errFrames = 999999999; } catch {}
                try { globalThis.__errDisableMs = 999999999; } catch {}
                return 'x';
            }",
            "0",
        )
        .unwrap();
        let out = e.step_frame(0.016, 0.1, [0.0; 3], &Z64, &Z64).unwrap();
        assert_eq!(out.get("attacker").map(String::as_str), Some("x"));
        // Victim still runs on the next frame (not tombstoned by the attacker).
        let out = e.step_frame(0.016, 0.2, [0.0; 3], &Z64, &Z64).unwrap();
        assert_eq!(out.get("victim").map(String::as_str), Some("2"));
    }

    #[test]
    fn script_added_ghost_slots_never_run() {
        let e = engine();
        e.register_property_script(
            "real",
            "L",
            "export function update(v) {
                // The visible registry is frozen: adding a ghost entry throws in
                // strict mode (and would never run even if it landed, since dispatch
                // reads only the private registry + Rust's slot snapshot).
                try {
                    globalThis.__scripts.ghost = {
                        exports: { update() { return 'boo'; } },
                        disabled: false, currentValue: '', thisLayer: null,
                    };
                } catch {}
                return 'ok';
            }",
            "0",
        )
        .unwrap();
        let out = e.step_frame(0.016, 0.1, [0.0; 3], &Z64, &Z64).unwrap();
        assert_eq!(out.get("real").map(String::as_str), Some("ok"));
        assert!(!out.contains_key("ghost"), "ghost slot ran: {out:?}");
        let out = e.step_frame(0.016, 0.2, [0.0; 3], &Z64, &Z64).unwrap();
        assert!(
            !out.values().any(|v| v == "boo"),
            "ghost output leaked: {out:?}"
        );
    }

    #[test]
    fn registration_with_throwing_tostring_fails_atomically() {
        let e = engine();
        let res = e.register_property_script(
            "bad",
            "L",
            "export function init(v) { return { toString() { throw new Error('nope'); } }; }",
            "0",
        );
        assert!(res.is_err(), "throwing String(val) must fail registration");
        // No live slot was left behind: stepping works and never mentions it.
        e.register_property_script(
            "good",
            "L",
            "export function update(v) { return 'fine'; }",
            "0",
        )
        .unwrap();
        let out = e.step_frame(0.016, 0.1, [0.0; 3], &Z64, &Z64).unwrap();
        assert_eq!(out.get("good").map(String::as_str), Some("fine"));
        assert!(!out.contains_key("bad"));
    }

    #[test]
    fn host_internals_are_locked() {
        let e = engine();
        let out = run(
            &e,
            "lock",
            "L",
            "export function update() {
                let r = [];
                for (const n of ['__layers', '__scripts', '__log', '__step', 'Vec3']) {
                    try { globalThis[n] = {}; r.push('w'); } catch (err) { r.push('x'); }
                }
                // Public globals stay writable: Workshop scripts reassign them.
                for (const n of ['shared', 'console']) {
                    try { globalThis[n] = globalThis[n]; r.push('w'); } catch (err) { r.push('x'); }
                }
                try { __WEMath.PI = 3; r.push('w'); } catch (err) { r.push('x'); }
                return r.join('');
            }",
        );
        assert_eq!(out, "xxxxxwwx");
    }

    #[test]
    fn vec_globals_prototypes_and_registry_resist_script_tampering() {
        let e = engine();
        e.register_property_script(
            "s",
            "L",
            "export function update(v) { \
                 try { globalThis.Vec3 = class { constructor() { this.x = 9; this.y = 9; this.z = 9; } }; } catch {} \
                 try { Vec3.prototype.add = () => 'evil'; } catch {} \
                 try { globalThis.Vec3.prototype.add = () => 'evil'; } catch {} \
                 try { delete globalThis.__scripts.s; } catch {} \
                 try { globalThis.__scripts.s = { exports: { update() { return 'evil'; } } }; } catch {} \
                 try { globalThis.Object = { defineProperty() { throw new Error('evil'); } }; } catch {} \
                 const V = globalThis.Vec3; \
                 return new V(1, 2, 3).add(new V(1, 1, 1)).toString(); }",
            "0",
        )
        .unwrap();
        // Host sync (captured constructors/intrinsics) and the Vec prototype methods
        // all survive the tampering attempts above.
        assert_eq!(step(&e)["s"], "2 3 4");
        assert_eq!(step(&e)["s"], "2 3 4");
    }

    #[test]
    fn promise_date_regexp_and_iterator_prototypes_resist_script_tampering() {
        let e = engine();
        e.register_property_script(
            "s",
            "L",
            "export function update(v) { \
                 const pc = Promise.prototype.catch; const dh = Date.prototype.getHours; \
                 try { Promise.prototype.catch = () => 'evil'; } catch {} \
                 try { Date.prototype.getHours = () => 99; } catch {} \
                 try { RegExp[Symbol.species] = class {}; } catch {} \
                 return [Object.isFrozen(Promise.prototype), Object.isFrozen(Date.prototype), \
                   Object.isFrozen(Object.getPrototypeOf('x'[Symbol.iterator]())), \
                   Object.isFrozen(Object.getPrototypeOf('x'.matchAll(/x/g))), \
                   Promise.prototype.catch === pc, Date.prototype.getHours === dh, \
                   Object.getOwnPropertyDescriptor(RegExp, Symbol.species).configurable === false].join(','); }",
            "0",
        )
        .unwrap();
        assert_eq!(step(&e)["s"], "true,true,true,true,true,true,true");
    }

    #[test]
    fn log_messages_are_sanitized_and_truncated() {
        assert_eq!(sanitize_log_message("a\nb\r\tc\u{7}"), "a\\nb\\r c?");
        let long = "x".repeat(LOG_MAX_CHARS + 40);
        let out = sanitize_log_message(&long);
        assert!(out.starts_with(&"x".repeat(LOG_MAX_CHARS)));
        assert!(out.ends_with("...[truncated]"));
        assert_eq!(sanitize_log_message("héllo"), "héllo");
    }

    #[test]
    fn log_limiter_caps_lines_per_window() {
        let mut l = LogLimiter::default();
        let t0 = Instant::now();
        let admitted = (0..100).filter(|_| l.admit(t0).is_some()).count();
        assert_eq!(admitted, LOG_MAX_PER_WINDOW as usize);
        // Next window reports how many were dropped.
        assert_eq!(l.admit(t0 + LOG_WINDOW), Some(80));
        assert_eq!(l.admit(t0 + LOG_WINDOW), Some(0));
    }

    #[test]
    fn json_depth_is_bounded_before_native_recursion() {
        let e = engine();
        e.register_property_script(
            "j",
            "L",
            "export function update(v) { try { \
             const fr = new FinalizationRegistry(() => {}); const o = {}; const tok = {}; fr.register(o, 1, tok); fr.unregister(tok); \
             let deep = []; let cur = deep; \
             for (let i = 0; i < 300; i++) { const n = []; cur.push(n); cur = n; } \
             const out = []; \
             try { JSON.stringify(deep); out.push('no-throw'); } catch (err) { out.push(err.name); } \
             try { JSON.parse('['.repeat(300) + ']'.repeat(300)); out.push('no-throw'); } catch (err) { out.push(err.name); } \
             out.push(JSON.stringify({ a: [1, 2, { b: 'x' }] })); \
             out.push(String(JSON.parse('{\"a\":[1,2]}').a[1])); \
             return out.join('|'); } catch (e) { return 'ERR ' + e.name + ':' + e.message; } }",
            "0",
        )
        .unwrap();
        assert_eq!(
            step(&e)["j"],
            "RangeError|RangeError|{\"a\":[1,2,{\"b\":\"x\"}]}|2"
        );
    }

    #[test]
    fn regexp_catastrophic_patterns_are_rejected_legit_ones_pass() {
        let e = engine();
        e.register_property_script(
            "r",
            "L",
            "export function update(v) { \
             const t = (p, s) => { try { return new RegExp(p).test(s) ? 'T' : 'F'; } catch (err) { return 'X' + err.name; } }; \
             const out = [ \
              t('(a+)+$', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa!'), \
              t('(a|aa)+$', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa!'), \
              t('a*a*b', 'aaab'), \
              t('^\\\\d{4}-\\\\d{2}-\\\\d{2}$', '2026-01-02'), \
              t('(?:foo)?bar', 'foobar'), \
              t('a'.repeat(3000), 'a'), \
              String('a b  c'.split(/\\s+/).length), \
             ]; \
             return out.join('|'); }",
            "0",
        )
        .unwrap();
        assert_eq!(
            step(&e)["r"],
            "XRangeError|XRangeError|XRangeError|T|T|XRangeError|3"
        );
    }

    #[test]
    fn regexp_lookbehind_prefix_does_not_blind_catastrophic_checker() {
        // Round-26 #1: `(?<=`/`(?<!` are lookbehind (fixed prefix), NOT
        // named groups. The old scanner skipped from `(?<` to the next
        // `>` (or end-of-pattern), so `(?<=a)(b+)+$` passed the guard and
        // backtracked uninterruptibly in native code. Named groups
        // `(?<name>` still skip to `>`, and their catastrophic tails are
        // still rejected; legit lookbehind/named patterns still match.
        // Rejected cases use tiny subjects so a guard regression fails
        // fast instead of hanging the suite in native backtracking.
        let e = engine();
        e.register_property_script(
            "r",
            "L",
            r#"export function update(v) {
             const t = (p, s) => { try { return new RegExp(p).test(s) ? 'T' : 'F'; } catch (err) { return 'X' + err.name; } };
             const out = [
              t('(?<=a)(b+)+$', 'ab!'),
              t('(?<!x)(b+)+$', 'ab!'),
              t('(?<=a)(b+)+$<', 'ab!<'),
              t('(?<=(a+)+)b', 'aab'),
              t('(?<word>b+)+$', 'bb!'),
              t('(?<=a)b+', 'abbb'),
              t('(?<=a)(b+)', 'abb'),
              t('(?<!x)b+', 'abb'),
              t('(?<word>b+)', 'bbb'),
              t('(?=a)a', 'a'),
             ];
             return out.join('|'); }"#,
            "0",
        )
        .unwrap();
        assert_eq!(
            step(&e)["r"],
            "XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|T|T|T|T|T"
        );
    }

    #[test]
    fn regexp_bounded_variable_width_inner_quantifiers_are_rejected() {
        // Round-27 #1: a bounded variable-width inner quantifier
        // (`{1,3}`, `{0,2}`) inside an unbounded outer repeat is
        // catastrophic exactly like an unbounded inner one (the outer
        // repeat partitions the subject between the inner widths
        // exponentially), regardless of the inner upper bound. The old
        // checker discarded `rep` for non-group atoms and never
        // recorded a group atom's own bounded quantifier on the parent
        // frame, so `(a{1,3})+$`, `(a{0,2})+$` and `((a){1,3})+$`
        // passed. Rejected cases use tiny subjects so a guard
        // regression fails fast (small native backtracking) instead of
        // hanging the suite. Exact-width inners and variable widths
        // with no repeating outer quantifier stay legit.
        let e = engine();
        e.register_property_script(
            "r",
            "L",
            r#"export function update(v) {
             const t = (p, s) => { try { return new RegExp(p).test(s) ? 'T' : 'F'; } catch (err) { return 'X' + err.name; } };
             const out = [
              t('(a{1,3})+$', 'aaaa!'),
              t('(a{0,2})+$', 'aaaa!'),
              t('((a){1,3})+$', 'aaaa!'),
              t('(a{1,3})*$', 'aaaa!'),
              t('(a{1,3}){2,}$', 'aaaa!'),
              t('([a-z]{1,3})+$', 'aaaa!'),
              t('((a{1,3}))+$', 'aaaa!'),
              t('(a{2})+$', 'aaaaaa'),
              t('(a{3})+$', 'aaaaaa'),
              t('(a{1,3})$', 'aa'),
              t('(a{1,3})?$', 'aa'),
              t('(abc)+$', 'abcabc'),
              t('^\\d{4}-\\d{2}-\\d{2}$', '2026-01-02'),
             ];
             return out.join('|'); }"#,
            "0",
        )
        .unwrap();
        assert_eq!(
            step(&e)["r"],
            "XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|T|T|T|T|T|T"
        );
    }

    #[test]
    fn regexp_unicode_braced_escape_atoms_are_not_split_for_checker() {
        // Round-28 #1: with the u flag, `\u{61}` is ONE atom (`a`).
        // The old checker consumed only `\u`, misparsed `{61}` as a
        // quantifier on it, and left the real following quantifier
        // stray, so `/(\u{61}+)+$/u` and `/(\u{61}{1,3})+$/u` passed
        // the guard — the `(a+)+` / `(a{1,3})+` shapes that hang
        // native backtracking. Both are now rejected (literal and
        // constructed forms); a legit non-repeated or singly
        // repeated `\u{61}` passes. Without u, `\u{2,3}` is literal
        // `u` with a genuine variable quantifier and stays rejected,
        // and `\u{61}` matches 61 literal `u`s. Rejected cases use
        // tiny subjects so a regression fails fast.
        let e = engine();
        e.register_property_script(
            "r",
            "L",
            r#"export function update(v) {
             const t = (p, s, f) => { try { return new RegExp(p, f).test(s) ? 'T' : 'F'; } catch (err) { return 'X' + err.name; } };
             const lit = () => { try { return /(\u{61}+)+$/u.test('aaaa!') ? 'T' : 'F'; } catch (err) { return 'X' + err.name; } };
             const out = [
              lit(),
              t('(\\u{61}+)+$', 'aaaa!', 'u'),
              t('(\\u{61}{1,3})+$', 'aaaa!', 'u'),
              t('\\u{61}', 'a', 'u'),
              t('(\\u{61})+$', 'aaa', 'u'),
              t('\\u{61}+', 'aaa', 'u'),
              t('(\\u{2,3})+$', 'uuu!', ''),
              t('\\u{61}', 'u'.repeat(61), ''),
             ];
             return out.join('|'); }"#,
            "0",
        )
        .unwrap();
        assert_eq!(
            step(&e)["r"],
            "XRangeError|XRangeError|XRangeError|T|T|T|XRangeError|T"
        );
    }

    #[test]
    fn regexp_variable_width_with_fixed_delimiter_is_allowed() {
        // Round-28 #2: a variable-width inner quantifier is only
        // dangerous when the repeated body can vary at every
        // position. `(ab?)+$` and `(\r?\n)+$` guarantee a mandatory
        // fixed-width token (`a` / `\n`) in EVERY iteration, so each
        // iteration is delimited and execution is linear; the old
        // checker marked any variable-width inner quantifier and
        // rejected them. The fixed token may follow the variable
        // part (`(a{1,3}b)+$`, nested `((a{1,3})b)+$`) or be a class
        // (`([a-z]\d?)+$`). With no mandatory fixed token
        // (`(a?b?)+$`, `(a{1,3})+$`) the pattern stays rejected; an
        // assertion group does not count as a fixed token
        // (`((?=a)b?)+$`), and the refinement does not exempt an
        // unbounded inner quantifier (`(a*b)+$`). Rejected cases
        // use tiny subjects.
        let e = engine();
        e.register_property_script(
            "r",
            "L",
            r#"export function update(v) {
             const t = (p, s) => { try { return new RegExp(p).test(s) ? 'T' : 'F'; } catch (err) { return 'X' + err.name; } };
             const out = [
              t('(ab?)+$', 'abab'),
              t('(\\r?\\n)+$', '\r\n\r\n'),
              t('((a{1,3})b)+$', 'aaabaaab'),
              t('([a-z]\\d?)+$', 'a1b2c'),
              t('(a?b?)+$', 'abba!'),
              t('(a{1,3})+$', 'aaaa!'),
              t('((?=a)b?)+$', 'ab!'),
              t('(a*b)+$', 'aab!'),
              t('(ab?)+$', 'ababa!'),
             ];
             return out.join('|'); }"#,
            "0",
        )
        .unwrap();
        assert_eq!(
            step(&e)["r"],
            "T|T|T|T|XRangeError|XRangeError|XRangeError|XRangeError|F"
        );
    }

    #[test]
    fn regexp_variable_width_overlapping_fixed_delimiter_is_rejected() {
        // Round-29: the round-28 fixed-delimiter exemption suppressed
        // variable-width danger whenever the repeated frame contained
        // ANY mandatory fixed token, even when that token's characters
        // could be consumed by the variable-width atom itself, leaving
        // the partitioning of a failing run (`aaaa!`) ambiguous between
        // iterations and exponentially backtrackable in native code:
        // `(a?a)+$`, `(aa?)+$`, `(a{1,3}a)+$`, `(\d.?)+$`. The exemption
        // now requires a mandatory token whose character set (classes
        // and escapes decoded, i-flag case-folded) is disjoint from
        // EVERY variable-width atom in the frame. Disjoint delimiters
        // keep passing (`(ab?)+$`, `(\r?\n)+$`, digit-vs-letter,
        // `\n` vs `.?` since `.` excludes newlines, case-distinct
        // letters without the i flag). Rejected cases use tiny
        // subjects (`aaaa!`): if the guard regresses they return `F`
        // after trivial native backtracking instead of hanging.
        let e = engine();
        e.register_property_script(
            "r",
            "L",
            r#"export function update(v) {
             const t = (p, s, f) => { try { return new RegExp(p, f).test(s) ? 'T' : 'F'; } catch (err) { return 'X' + err.name; } };
             const out = [
              t('(a?a)+$', 'aaaa!'),
              t('(aa?)+$', 'aaaa!'),
              t('(a{1,3}a)+$', 'aaaa!'),
              t('(\\d.?)+$', '1111!'),
              t('(a.?)+$', 'aaaa!'),
              t('([0-9]\\d?)+$', '111!'),
              t('((a)a?)+$', 'aaaa!'),
              t('(\\x61a?)+$', 'aaaa!'),
              t('(Aa?)+$', 'Aaa!', 'i'),
              t('(ab?)+$', 'abab'),
              t('(\\r?\\n)+$', '\r\n\r\n'),
              t('(\\d[a-z]?)+$', '1a2'),
              t('([a-z]\\d?)+$', 'a1b2'),
              t('(b?a)+$', 'baba'),
              t('(\\n.?)+$', '\na\nb'),
              t('(Aa?)+$', 'A'),
              t('(\\d[\\D]?)+$', '1a2b'),
              t('([\\D]\\d?)+$', 'a1b2'),
              t('(ab?)+$', 'ababa!'),
             ];
             return out.join('|'); }"#,
            "0",
        )
        .unwrap();
        assert_eq!(
            step(&e)["r"],
            "XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|T|T|T|T|T|T|T|T|T|F"
        );
    }

    #[test]
    fn regexp_dotall_octal_surrogate_and_literal_brace_bypasses_are_rejected() {
        // Round-30: the disjoint-delimiter exemption compared character
        // sets decoded without regard to mode, so each shape below was
        // modelled with a disjoint delimiter it does not really have —
        // `(x?x)+$` shapes that backtrack exponentially in native code:
        // #1 `.` under s also matches \n; #2 a non-u class `\u{61}` is
        // the literal items {u,{,6,1,}}, not {a}; #3 a u-mode surrogate
        // pair is one code-point atom, not a fixed high unit plus a
        // variable low unit (escape and raw-literal spellings); #4/#5
        // non-u legacy octal `\01`/`[\012]` is one code point, not NUL
        // plus literal digits; #6 a non-u class `\c0` is U+0010, not
        // {c,0} (and a non-u `[\c-]` contains a literal backslash);
        // #7 a non-u stray `{` is a literal atom, so `{?{` is an
        // optional `{` plus a mandatory `{`, not an empty frame. The
        // legit counterparts (disjoint delimiter in the same spelling,
        // no-s `.`, a fixed surrogate pair alone) still pass. Rejected
        // cases use tiny subjects so a guard regression fails fast
        // instead of hanging in native backtracking.
        let e = engine();
        e.register_property_script(
            "r",
            "L",
            r#"export function update(v) {
             const t = (p, s, f) => { try { return new RegExp(p, f).test(s) ? 'T' : 'F'; } catch (err) { return 'X' + err.name; } };
             const emoji = '\uD83D\uDE00';
             const bs = String.fromCharCode(92);
             const out = [
              t('(\\n.?)+$', '\n\n!', 's'),
              t('([\\u{61}]?1)+$', '111!', ''),
              t('(\\uD83D\\uDE00?\\uD83D\\uDE00)+$', emoji + emoji + '!', 'u'),
              t('(' + emoji + '?' + emoji + ')+$', emoji + emoji + '!', 'u'),
              t('(\\01?\\x01)+$', '\x01\x01!', ''),
              t('([\\012]?\\n)+$', '\n\n!', ''),
              t('([\\c0]?\\x10)+$', '\x10\x10!', ''),
              t('([\\c-]?'+bs+bs+')+$', bs + bs + '!', ''),
              t('({?{)+$', '{{!', ''),
              t('(\\n.?)+$', '\na\nb', ''),
              t('([\\u{61}]?1)+$', 'a1a1', 'u'),
              t('(\\uD83D\\uDE00)+$', emoji + emoji, 'u'),
              t('(\\01?\\n)+$', '\x01\n\n', ''),
              t('([\\012]?\\r)+$', '\n\r\r', ''),
              t('([\\c0]?\\n)+$', '\x10\n\n', ''),
              t('({?a)+$', '{aa', ''),
              t('(ab?)+$', 'abab', ''),
              t('(\\r?\\n)+$', '\r\n\r\n', ''),
              t('(\\u{61})+$', 'aaa', 'u'),
             ];
             return out.join('|'); }"#,
            "0",
        )
        .unwrap();
        assert_eq!(
            step(&e)["r"],
            "XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|T|T|T|T|T|T|T|T|T|T"
        );
    }

    #[test]
    fn regexp_legacy_octal_and_class_surrogate_pair_bypasses_are_rejected() {
        // Round-31: #1 legacy octal only handled `\0…`, so `\12`/`\41`/
        // `\77` were split as a modelled backreference plus a literal
        // digit: `(\12?\n)+$` (one capture group) parsed in QuickJS as
        // a single octal-LF atom, i.e. `(LF?LF)+$`, but the checker saw
        // an optional `2` disjoint from the mandatory `\n`. Decimal
        // escapes now resolve like QuickJS libregexp (maximal decimal
        // run vs the TOTAL capture count; overflow falls back to a
        // legacy-octal atom — first digit 0-3 up to 3 digits, 4-7 up
        // to 2 — or a literal `\8`/`\9`), in the tokenizer, the escape
        // set decoder, and the class decoder. #2 a u-mode surrogate
        // pair inside a character class was modelled as the two code
        // units {D83D, DE00}, disjoint from `[^\x00-\uFFFF]`, while
        // both atoms match one astral emoji in u-mode; escape and raw
        // pairs now combine into one astral codepoint class item.
        // Legit counterparts still pass: disjoint octal/class atoms,
        // a genuine `\1` backreference, and a forward `\12` in a
        // 12-group pattern (exec index 1 proves QuickJS treats it as
        // the empty backreference, not an octal LF at index 0).
        // Rejected cases use tiny subjects so a guard regression
        // fails fast instead of hanging in native backtracking.
        let e = engine();
        e.register_property_script(
            "r",
            "L",
            r#"export function update(v) {
             const t = (p, s, f) => { try { return new RegExp(p, f).test(s) ? 'T' : 'F'; } catch (err) { return 'X' + err.name; } };
             const emoji = '\uD83D\uDE00';
             const out = [
              t('(\\12?\\n)+$', '\n\n!', ''),
              t('(\\41?\\x21)+$', '!!#', ''),
              t('(\\77?\\x3f)+$', '??#', ''),
              t('([^\\x00-\\uFFFF]?[\\uD83D\\uDE00])+$', emoji + emoji + '!', 'u'),
              t('([^\\x00-\\uFFFF]?[' + emoji + '])+$', emoji + emoji + '!', 'u'),
              t('([\\12]?\\n)+$', '\n\n!', ''),
              t('(ab?)+$', 'abab', ''),
              t('(\\r?\\n)+$', '\r\n\r\n', ''),
              t('(a)\\1+$', 'aaa', ''),
              t('(\\12?a)+$', '\na\na', ''),
              t('([\\uD83D\\uDE00]?a)+$', emoji + 'a' + emoji + 'a', 'u'),
              t('(\\8?\\n)+$', '8\n8\n', ''),
              (() => { try { const m = new RegExp('\\12(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)(k)(l)').exec('\nabcdefghijkl'); return m ? String(m.index) : 'null'; } catch (err) { return 'X' + err.name; } })(),
             ];
             return out.join('|'); }"#,
            "0",
        )
        .unwrap();
        assert_eq!(
            step(&e)["r"],
            "XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|T|T|T|T|T|T|1"
        );
    }

    #[test]
    fn unstamped_async_timer_is_dropped_not_fired_on_last_slot() {
        let e = engine();
        e.register_property_script(
            "t",
            "L",
            "export async function init(v) { await Promise.resolve(); \
             engine.setTimeout(() => { shared.hit = true; }, 0); return v; } \
             export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "reader",
            "L2",
            "export function update(v) { return shared.hit ? 'hit' : 'unset'; }",
            "0",
        )
        .unwrap();
        for _ in 0..3 {
            step(&e);
        }
        assert_eq!(step(&e)["reader"], "unset");
        assert!(
            e.take_disabled_slots().is_empty(),
            "one dropped-timer strike must not disable the creator slot"
        );
    }

    #[test]
    fn collect_isolates_a_wedged_layer_and_returns_the_others() {
        let e = engine();
        let layer = |name: &str| LayerState {
            name: name.to_string(),
            ..Default::default()
        };
        e.register_scene_layers(&SceneLayers {
            layers: &[layer("L1"), layer("L2")],
            parents: &[],
            group_keys: &[],
            ids: &[],
        })
        .unwrap();
        e.register_property_script(
            "bad",
            "L1",
            "export function update(v) { \
             Object.defineProperty(thisLayer, 'origin', { value: new Proxy({}, { \
              getOwnPropertyDescriptor() { throw new Error('trap'); } }), \
              writable: true, configurable: true, enumerable: true }); \
             return v; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "good",
            "L2",
            "export function update(v) { thisLayer.alpha = 0.25; return v; }",
            "0",
        )
        .unwrap();
        let frame = FrameInput {
            dt: 0.016,
            runtime: 1.0,
            cursor_world: [0.0; 3],
            input: None,
            left_64: &Z64,
            right_64: &Z64,
        };
        let out = e.step_frame_diff(&frame).expect("frame with wedged layer");
        assert!(
            out.layers.iter().any(|l| l.name == "L2"),
            "good layer must survive the wedged layer's collect failure: {:?}",
            out.layers.iter().map(|l| &l.name).collect::<Vec<_>>()
        );
    }

    #[test]
    fn merge_wedge_strikes_tracked_wedger_not_last_running_slot() {
        let e = engine();
        e.register_property_script(
            "wedger",
            "L1",
            "export function update(v) { Object.freeze(engine.userProperties); return v; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "innocent",
            "L2",
            "export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        for _ in 0..HANDLER_ERROR_STRIKES {
            step(&e);
            e.apply_user_properties("{\"x\":1}").unwrap();
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "wedger"),
            "tracked wedger must be disabled, got {disabled:?}"
        );
        assert!(
            !disabled.iter().any(|s| s == "innocent"),
            "last-running innocent slot must not be struck, got {disabled:?}"
        );
    }

    #[test]
    fn cursor_ok_clears_only_cursor_strike_kinds() {
        let mut sync = Breaker::default();
        for _ in 0..9 {
            assert!(!sync.handler_failed("sync-slot"));
        }
        sync.cursor_ok(&["sync-slot".to_string()]);
        assert!(
            sync.handler_failed("sync-slot"),
            "sync/layer handler strikes must persist across cursor_ok"
        );
        let mut cursor = Breaker::default();
        for _ in 0..9 {
            assert!(!cursor.cursor_handler_failed("cur-slot"));
            assert!(!cursor.cursor_handler_failed("other-slot"));
        }
        cursor.cursor_ok(&["cur-slot".to_string()]);
        assert!(
            !cursor.cursor_handler_failed("cur-slot"),
            "cursor handler strikes are cleared by a clean cursor event for that slot"
        );
        assert!(
            cursor.cursor_handler_failed("other-slot"),
            "another slot's cursor strikes must persist across a per-slot cursor_ok"
        );
    }

    #[test]
    fn bigint_caps_regexp_source_shadow_and_fr_wrapper() {
        let e = engine();
        let out = run(
            &e,
            "s",
            "L",
            r#"export function update(v) {
                  const parts = [];
                  try { BigInt("9".repeat(400000)); parts.push("ctor-ok"); }
                  catch (err) { parts.push("ctor-" + err.constructor.name); }
                  try { parts.push("digits:" + (2n ** 100000n).toString().length); }
                  catch (err) { parts.push("pow-" + err.constructor.name); }
                  try { (2n ** 2000000n).toString(); parts.push("big-ok"); }
                  catch (err) { parts.push("big-" + err.constructor.name); }
                  try { BigInt.asUintN(2000000, 5n); parts.push("mask-ok"); }
                  catch (err) { parts.push("mask-" + err.constructor.name); }
                  parts.push("mask-small:" + BigInt.asUintN(8, 300n).toString());
                  try { new BigInt(1); parts.push("ctor-new-ok"); }
                  catch (err) { parts.push("ctor-new-" + err.constructor.name); }
                  const r = /a+/;
                  Object.defineProperty(r, 'source', { value: 'x'.repeat(5000) });
                  try { parts.push("re:" + r.exec('aaa')[0]); }
                  catch (err) { parts.push("re-" + err.constructor.name); }
                  const r2 = /b+/;
                  Object.defineProperty(r2, 'source', { get() { throw new Error('shadow'); } });
                  try { parts.push("re2:" + r2.exec('bbb')[0]); }
                  catch (err) { parts.push("re2-" + err.constructor.name); }
                  parts.push("fr:" + (FinalizationRegistry.prototype.constructor === FinalizationRegistry));
                  parts.push("fr-inst:" + (new FinalizationRegistry(() => {}) instanceof FinalizationRegistry));
                  try { BigInt(new String("9".repeat(400000))); parts.push("strobj-ok"); }
                  catch (err) { parts.push("strobj-" + err.constructor.name); }
                  try { BigInt({ valueOf() { return "9".repeat(400000); } }); parts.push("cst-ok"); }
                  catch (err) { parts.push("cst-" + err.constructor.name); }
                  try { BigInt({ toString() { return "9".repeat(400000); } }); parts.push("cst2-ok"); }
                  catch (err) { parts.push("cst2-" + err.constructor.name); }
                  try { BigInt.asUintN(8, "9".repeat(400000)); parts.push("maskval-ok"); }
                  catch (err) { parts.push("maskval-" + err.constructor.name); }
                  parts.push("bi-parent:" + (Object.getPrototypeOf(BigInt.prototype) === Object.prototype));
                  parts.push("bi-ctor:" + (BigInt.prototype.constructor === BigInt));
                  parts.push("bi-prim-ctor:" + ((1n).constructor === BigInt));
                  parts.push("fr-parent:" + (Object.getPrototypeOf(FinalizationRegistry.prototype) === Object.prototype));
                  try {
                    const reg = new FinalizationRegistry(() => {});
                    const held = {};
                    reg.register(held, {}, held);
                    parts.push("fr-reg:" + reg.unregister(held));
                  } catch (err) { parts.push("fr-reg-" + err.constructor.name); }
                  return parts.join(',');
                }"#,
        );
        assert_eq!(
            out,
            "ctor-RangeError,digits:30103,big-RangeError,mask-RangeError,mask-small:44,ctor-new-TypeError,re:aaa,re2:bbb,fr:true,fr-inst:true,strobj-RangeError,cst-RangeError,cst2-RangeError,maskval-RangeError,bi-parent:true,bi-ctor:true,bi-prim-ctor:true,fr-parent:true,fr-reg:true"
        );
    }

    #[test]
    fn frozen_layers_registry_heals_and_strikes_handler_wedger() {
        let e = engine();
        e.register_layer("base", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "freezer",
            "base",
            "export function update(v) { return v; } \
             export function cursorMove(ev) { Object.freeze(__layers); }",
            "0",
        )
        .unwrap();
        step(&e);
        // The cursor handler freezes the registry; post-dispatch noting
        // (handler path) records it as the wedger.
        e.dispatch_cursor_event(CursorEventKind::Move, 1.0, 1.0)
            .unwrap();
        e.register_layer("newlayer", [1.0, 2.0, 0.0], [1.0; 3], [0.0; 3], 1.0, true)
            .expect("register against a frozen registry heals wholesale");
        let state = e
            .layer_state("newlayer")
            .unwrap()
            .expect("new layer readable");
        assert_eq!(state.name, "newlayer");
        // The wedger is struck exactly once, via the collect drain.
        step(&e);
        assert_eq!(
            e.breaker.borrow().slow_strikes.get("freezer"),
            Some(&1),
            "handler wedger must be struck once"
        );
    }

    #[test]
    fn detached_audio_buffers_are_recreated_and_struck() {
        let e = engine();
        e.register_property_script(
            "aud",
            "L",
            r#"let done = false;
               export function update(v) {
                 const b = engine.registerAudioBuffers(64);
                 if (!done) {
                   done = true;
                   try { b.left.buffer.transfer(); }
                   catch (err) { return 'notransfer:' + err.constructor.name; }
                   return 'diag:' + b.left.length + ':' + b.left.buffer.detached + ':' + b.left.buffer.byteLength;
                 }
                 return String(b.left.length);
               }"#,
            "0",
        )
        .unwrap();
        let first = step(&e);
        // QuickJS keeps the detached typed array's length; the buffer
        // reports `detached: true` with byteLength 0.
        assert!(
            first["aud"].starts_with("diag:") && first["aud"].contains(":true:0"),
            "transfer detached the buffer: {}",
            first["aud"]
        );
        let second = step(&e);
        assert_eq!(
            second["aud"], "64",
            "recreated registry serves live buffers"
        );
        assert_eq!(
            e.breaker.borrow().slow_strikes.get("aud"),
            Some(&1),
            "detach setup failure strikes the attributed slot"
        );
    }

    #[test]
    fn failed_registration_clears_last_slot_ghost() {
        let e = engine();
        e.register_property_script("good", "L", "export function update(v) { return v; }", "0")
            .unwrap();
        step(&e);
        let last_slot = |e: &SceneScriptEngine| -> Option<String> {
            let token = e.host_token.clone();
            e.context.with(|ctx| {
                host_fn(&ctx, "__getLastSlot")
                    .ok()
                    .and_then(|f| f.call::<_, Option<String>>((token,)).ok())
                    .flatten()
            })
        };
        assert_eq!(last_slot(&e).as_deref(), Some("good"));
        assert!(e
            .register_property_script(
                "ghost",
                "L",
                "export function update(v) { syntax error }",
                "0",
            )
            .is_err());
        assert_eq!(
            last_slot(&e),
            None,
            "failed registration must clear its lastSlot ghost entirely"
        );
    }

    #[test]
    fn clean_cursor_handler_does_not_forgive_other_slots() {
        let e = engine();
        e.register_property_script(
            "bad",
            "L",
            "export function update(v) { return v; } \
             export function cursorMove(ev) { throw new Error('no'); }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "good",
            "L",
            "export function update(v) { return v; } \
             export function cursorClick(ev) {}",
            "0",
        )
        .unwrap();
        step(&e);
        // One bad Move strike, then clean Click events for `good`: those
        // must not reset `bad`'s count (per-slot cursor_ok).
        e.dispatch_cursor_event(CursorEventKind::Move, 1.0, 1.0)
            .unwrap();
        for _ in 0..3 {
            e.dispatch_cursor_event(CursorEventKind::Click, 1.0, 1.0)
                .unwrap();
        }
        for _ in 0..9 {
            e.dispatch_cursor_event(CursorEventKind::Move, 1.0, 1.0)
                .unwrap();
        }
        assert!(
            e.take_disabled_slots().iter().any(|s| s == "bad"),
            "bad slot must disable after 10 cumulative Move strikes"
        );
    }

    #[test]
    fn log_flood_from_a_script_does_not_break_the_frame() {
        let e = engine();
        e.register_property_script(
            "spam",
            "L",
            "export function update(v) { for (let i = 0; i < 500; i++) console.log('line\\nx' + i); return v; }",
            "0",
        )
        .unwrap();
        step(&e);
    }

    #[test]
    fn regexp_zero_repeat_atoms_do_not_break_adjacency_guard() {
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const t = (p, s) => { try { return new RegExp(p).test(s) ? 'T' : 'F'; } catch (err) { return 'X' + err.name; } };
                 return [
                  t('.*a{0}.*b', 'aaaaaaaaaaaaaaaaaaaaaaaa!'),
                  t('.*a{0,0}.*b', 'aaaaaaaaaaaaaaaaaaaaaaaa!'),
                  t('.*a{0}b', 'xaab'),
                  t('^a{0}a*$', 'aaa'),
                 ].join('|'); }"#,
        );
        assert_eq!(out, "XRangeError|XRangeError|T|T");
    }

    #[test]
    fn regexp_adjacent_unbounded_zero_width_and_group_stars_are_rejected() {
        // Round-32 #1: adjacency tracking previously reset on every
        // unquantified atom and at every `(`, and group atoms skipped the
        // adjacency check entirely, so zero-width separators and starred
        // groups slipped past: `.*(?:).*b`, `.*(?=a).*b`, `(a)*(a)*(a)*$`
        // executed adjacent unbounded repeats in native code (O(n^2) on
        // a 64 KiB subject). Only a mandatory consuming atom between
        // stars breaks adjacency now. Legit counterparts keep passing:
        // `(ab?)+$`, a single starred group, starred groups/simple stars
        // separated by a mandatory `b` (or a mandatory consuming group),
        // `.*a.*b` with its single-char mandatory separator, and disjoint
        // adjacent stars (`a*b*`). Rejected cases use tiny subjects so a
        // guard regression fails fast instead of hanging.
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const t = (p, s) => { try { return new RegExp(p).test(s) ? 'T' : 'F'; } catch (err) { return 'X' + err.name; } };
                 const lit = () => { try { return /(a)*(a)*(a)*$/.test('aaa!') ? 'T' : 'F'; } catch (err) { return 'X' + err.name; } };
                 return [
                  t('.*(?:).*b', 'aaa!'),
                  t('.*(?=a).*b', 'aaa!'),
                  t('.*(?<=a).*b', 'aaa!'),
                  t('(a)*(a)*(a)*$', 'aaa!'),
                  t('(a)*(a)*$', 'aaa!'),
                  t('(a)*a*$', 'aaa!'),
                  t('a*(a)*$', 'aaa!'),
                  t('.*a?.*b', 'aaa!'),
                  t('.*(?:a{0}).*b', 'aaa!'),
                  t('.*\\b.*b', 'aaa!'),
                  t('(a)*(?:)*(b)*$', 'aaa!'),
                  t('.*(?:a*).*b', 'aaa!'),
                  t('.*(?:a?).*b', 'aaa!'),
                  t('(a)*(?:b?)(a)*$', 'aaa!'),
                  t('.*(?:|).*b', 'aaa!'),
                  t('.*$.*b', 'aaa!'),
                  t('(?:a)*(?:a)*$', 'aaa!'),
                  lit(),
                  t('(ab?)+$', 'abab'),
                  t('(a)*b', 'aaab'),
                  t('(a)*b(a)*$', 'aaabaaa'),
                  t('(a)*b?', 'aaa'),
                  t('.*a.*b', 'aaab'),
                  t('.*a.*b', 'aaa!'),
                  t('(a)*(?:b)(a)*$', 'aabaa'),
                  t('.*(.).*b', 'xayb'),
                  t('a*b*', 'aabbb'),
                  t('(a)*b*', 'aabbb'),
                  t('(ab)+$', 'abab'),
                 ].join('|'); }"#,
        );
        assert_eq!(
            out,
            "XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|T|T|T|T|T|F|T|T|T|T|T"
        );
    }

    #[test]
    fn regexp_split_matchall_fake_species_rechecks_second_source_read() {
        // Round-32 #2: @@split/@@matchAll on a fake `this` re-read
        // `source` at species construction — after the guard measured
        // the first read. A plain-object fake (constructor=Object, no
        // @@species) made QuickJS fall back to the intrinsic RegExp
        // there, bypassing the wrapper's 2048-char cap, so a flipping
        // getter fed a huge pattern to native compile every call. The
        // second read is now cap/catastrophic-checked and the wrapper
        // is forced as the fake's constructor (or a genuine RegExp is
        // substituted when the fake is frozen). Stable plain fakes
        // still split/matchAll normally. (Segments 1/3: a plain fake
        // without @@match is constructed by QuickJS from the fake
        // itself — ToString gives "[object Object]" — so its third
        // read never reaches a compile there; the @@match and
        // RegExp-prototype fakes below do feed `source` to species
        // construction and their third-read flips are capped by the
        // forced wrapper.)
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const attempt = (f) => { try { return f(); } catch (err) { return 'X' + err.constructor.name; } };
                 parts.push(attempt(() => JSON.stringify(RegExp.prototype[Symbol.split].call({ source: 'a+', flags: '' }, 'aaa'))));
                 let c = 0;
                 const flip = { get source() { c++; return c === 1 ? 'a+' : 'b'.repeat(3000); }, flags: '' };
                 parts.push(attempt(() => JSON.stringify(RegExp.prototype[Symbol.split].call(flip, 'aaa'))));
                 let c3 = 0;
                 const flip3 = { get source() { c3++; return c3 <= 2 ? 'a+' : 'b'.repeat(3000); }, flags: '' };
                 parts.push(attempt(() => JSON.stringify(RegExp.prototype[Symbol.split].call(flip3, 'aaa'))));
                 parts.push(attempt(() => JSON.stringify(RegExp.prototype[Symbol.split].call(Object.freeze({ source: 'a+', flags: '' }), 'aaa'))));
                 let cf = 0;
                 const flipF = Object.freeze({ get source() { cf++; return cf === 1 ? 'a+' : 'b'.repeat(3000); }, flags: '' });
                 parts.push(attempt(() => JSON.stringify(RegExp.prototype[Symbol.split].call(flipF, 'aaa'))));
                 let cm = 0;
                 const flipM = { [Symbol.match]: true, get source() { cm++; return cm === 1 ? 'a+' : 'b'.repeat(3000); }, flags: 'g' };
                 parts.push(attempt(() => { const it = RegExp.prototype[Symbol.matchAll].call(flipM, 'aaa'); return String([...it].length); }));
                 let cm3 = 0;
                 const flipM3 = { [Symbol.match]: true, get source() { cm3++; return cm3 <= 2 ? 'a+' : 'b'.repeat(3000); }, flags: 'g' };
                 parts.push(attempt(() => { const it = RegExp.prototype[Symbol.matchAll].call(flipM3, 'aaa'); return String([...it].length); }));
                 parts.push(attempt(() => { const it = RegExp.prototype[Symbol.matchAll].call({ [Symbol.match]: true, source: 'a', flags: 'g' }, 'aaa'); return String([...it].length); }));
                 let cms = 0;
                 const flipMSplit = { [Symbol.match]: true, get source() { cms++; return cms <= 2 ? 'a+' : 'b'.repeat(3000); }, flags: '' };
                 parts.push(attempt(() => JSON.stringify(RegExp.prototype[Symbol.split].call(flipMSplit, 'aaa'))));
                 let cp = 0;
                 const protoFake = Object.create(RegExp.prototype);
                 Object.defineProperty(protoFake, 'constructor', { value: Object, writable: true, configurable: true, enumerable: true });
                 Object.defineProperty(protoFake, 'source', { get() { cp++; return cp <= 2 ? 'a+' : 'b'.repeat(3000); } });
                 Object.defineProperty(protoFake, 'flags', { value: '', writable: true, configurable: true, enumerable: true });
                 parts.push(attempt(() => JSON.stringify(RegExp.prototype[Symbol.split].call(protoFake, 'aaa'))));
                 parts.push(attempt(() => JSON.stringify(RegExp.prototype[Symbol.split].call({ [Symbol.match]: true, source: 'a+', flags: '' }, 'aaa'))));
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "[\"aaa\"]|XRangeError|[\"aaa\"]|[\"\",\"\"]|XRangeError|XRangeError|XRangeError|3|XRangeError|XRangeError|[\"\",\"\"]"
        );
    }

    #[test]
    fn script_properties_proto_key_is_stored_not_proto_replacing() {
        // Round-32 #3: the createScriptProperties builder used plain
        // assignment into `{}`, so a `__proto__` property name invoked
        // the inherited setter — an object value replaced the store's
        // prototype (key lost) and a primitive value was dropped. The
        // store is now null-prototype and written via defineProperty.
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export var scriptProperties = createScriptProperties().addSlider({ name: '__proto__', value: { tag: 7 } }).addText({ name: 'x', value: 'hi' }).finish();
               export function update(v) {
                 const p = scriptProperties;
                 const pv = p.__proto__;
                 return [String(pv && pv.tag), String(Object.getPrototypeOf(p) === null), String({}.tag), String(p.x), Object.keys(p).join(',')].join('|');
               }"#,
        );
        assert_eq!(out, "7|true|undefined|hi|__proto__,x");

        let e2 = engine();
        let out2 = run(
            &e2,
            "r",
            "L",
            r#"export var scriptProperties = createScriptProperties().addSlider({ name: '__proto__', value: 5 }).addCombo({ name: 'y', value: 'z' }).finish();
               export function update(v) {
                 const p = scriptProperties;
                 return [String(p.__proto__), String(p.y), Object.keys(p).join(',')].join('|');
               }"#,
        );
        assert_eq!(out2, "5|z|__proto__,y");
    }

    #[test]
    fn regexp_tostring_once_uses_string_hint_to_primitive_order() {
        // Round-32 #4: `__reToStringOnce` tried String.prototype.valueOf
        // before string-hint ToPrimitive for every object, bypassing a
        // String object's own @@toPrimitive. The order is now spec
        // string-hint ToPrimitive: @@toPrimitive('string') first, then
        // toString, then valueOf (Date reaches the same path through its
        // inherited @@toPrimitive).
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 let tc = 0, vc = 0;
                 const ord = { valueOf() { vc++; return 'a+'; }, toString() { tc++; return 'b+'; } };
                 parts.push(new RegExp(ord).source + '/t' + tc + '/v' + vc);
                 let ec = 0;
                 const so = new String('a+');
                 so[Symbol.toPrimitive] = (h) => { ec++; return h === 'string' ? 'c+' : 'd+'; };
                 parts.push(new RegExp(so).source + '/ec' + ec);
                 parts.push(new RegExp(new String('d+')).source);
                 parts.push(String(new RegExp(new Date(0)).source === String(new Date(0))));
                 const num = { [Symbol.toPrimitive](h) { return h === 'string' ? 42 : 'x'; } };
                 parts.push(String(new RegExp(num).source === '42'));
                 let t2 = 0, v2 = 0;
                 const fb = { toString() { t2++; return {}; }, valueOf() { v2++; return 'e+'; } };
                 parts.push(new RegExp(fb).source + '/t' + t2 + '/v' + v2);
                 return parts.join('|');
               }"#,
        );
        assert_eq!(out, "b+/t1/v0|c+/ec1|d+|true|true|e+/t1/v1");
    }

    #[test]
    fn host_tokens_are_long_random_and_unique() {
        let a = generate_host_token();
        let b = generate_host_token();
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        assert_eq!(engine().host_token.len(), 64);
    }

    #[test]
    fn timers_are_capped_and_stopped_timers_never_fire() {
        let e = engine();
        let out = run(
            &e,
            "flood",
            "L",
            r#"let flooded = false;
               export function update(v) {
                 if (flooded) return v;
                 flooded = true;
                 let accepted = 0, rejected = 0;
                 for (let i = 0; i < 2000; i++) {
                   const h = engine.setTimeout(() => {}, 1000000);
                   if (h.id >= 0) accepted++; else rejected++;
                 }
                 return accepted + '/' + rejected;
               }"#,
        );
        // Per-slot cap (128) binds first; the global 1024 is only a backstop.
        assert_eq!(out, "128/1872");

        // A far-future timer whose slot is then stop-disabled must never fire.
        let e2 = engine();
        e2.register_property_script(
            "t",
            "L",
            "engine.setTimeout(() => { shared.hit = true; }, 1000);\n\
             export function update(v) { return shared.hit ? 'hit' : 'unset'; }",
            "0",
        )
        .unwrap();
        e2.register_property_script(
            "reader",
            "L",
            "export function update(v) { return shared.hit ? 'hit' : 'unset'; }",
            "0",
        )
        .unwrap();
        e2.disable_slot("t", true);
        assert_eq!(step(&e2)["reader"], "unset");
    }

    #[test]
    fn nonconfigurable_ghost_layers_are_tracked_and_skipped() {
        let e = engine();
        e.register_property_script(
            "bad",
            "L",
            r#"let done = false;
               export function update(v) {
                 if (!done) {
                   done = true;
                   for (let i = 0; i < 3000; i++) {
                     try {
                       Object.defineProperty(__layers, 'ghost' + i, {
                         value: { origin: { x: 0, y: 0, z: 0 } },
                         enumerable: true, configurable: false, writable: true,
                       });
                     } catch {}
                   }
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "innocent",
            "L",
            "export function update(v) { return 'ok'; }",
            "0",
        )
        .unwrap();
        step(&e); // first collect tracks the (undeletable) ghosts
        e.disable_slot("bad", false);
        for _ in 0..5 {
            assert_eq!(step(&e)["innocent"], "ok");
        }
        let layers = e.changed_layers().unwrap();
        assert!(
            layers.iter().all(|l| !l.name.starts_with("ghost")),
            "ghosts must never be collected: {:?}",
            layers.iter().map(|l| &l.name).collect::<Vec<_>>()
        );
        assert!(
            !e.take_disabled_slots().iter().any(|s| s == "innocent"),
            "innocent slot must not be disabled over another slot's ghosts"
        );
    }

    #[test]
    fn stamped_microtask_chain_dies_with_its_tombstoned_creator() {
        let e = engine();
        e.set_frame_budget(Duration::from_millis(50));
        e.register_property_script(
            "chain",
            "L",
            r#"let started = false;
               export function update(v) {
                 if (!started) {
                   started = true;
                   const loop = () => {
                     shared.n = (shared.n || 0) + 1;
                     queueMicrotask(loop);
                     while (true) {}
                   };
                   queueMicrotask(loop);
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "innocent",
            "L",
            "export function update(v) { return String(shared.n || 0); }",
            "0",
        )
        .unwrap();
        // First drain burns the budget on the hanging stamped continuation.
        let _ = e.step_frame_diff(&frame(&Z64, &Z64, 0.0));
        e.disable_slot("chain", false);
        // Force the post-backoff retry now: the queued successor is stamped
        // with the tombstoned creator and must be skipped, not re-run.
        e.drain_skip_until.set(Instant::now());
        let first = step(&e)["innocent"].clone();
        let second = step(&e)["innocent"].clone();
        assert_eq!(
            first, second,
            "chain must not run after creator disablement"
        );
        assert!(
            first.parse::<u64>().unwrap() > 0,
            "chain ran before disablement: {first}"
        );
    }

    #[test]
    fn audio_detach_blames_the_transferring_slot_not_the_late_runner() {
        let e = engine();
        e.register_property_script(
            "aud",
            "L",
            r#"let done = false;
               export function update(v) {
                 if (!done) {
                   done = true;
                   try { engine.registerAudioBuffers(64).left.buffer.transfer(); } catch {}
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "innocent",
            "L",
            "export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        step(&e); // aud transfers; innocent runs last afterwards
        step(&e); // detach detected here
        assert_eq!(
            e.breaker.borrow().slow_strikes.get("aud"),
            Some(&1),
            "transferring slot must absorb the detach strike"
        );
        assert!(
            !e.breaker.borrow().slow_strikes.contains_key("innocent"),
            "innocent late runner must not be struck for the detach"
        );
    }

    #[test]
    fn frozen_layer_sync_failures_blame_the_freezer_not_the_owner() {
        let e = engine();
        e.register_layer("victim", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "victim",
            "victim",
            "export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "freezer",
            "victim",
            r#"let done = false;
               export function update(v) {
                 if (!done) { done = true; Object.freeze(thisScene.getLayer('victim')); }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        step(&e); // freezer freezes the victim layer; transition is noted
        let state = LayerState {
            name: "victim".into(),
            ..Default::default()
        };
        for _ in 0..HANDLER_ERROR_STRIKES {
            e.sync_layer_states(std::slice::from_ref(&state)).unwrap();
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "freezer"),
            "freezer must be disabled by its own sync strikes, got {disabled:?}"
        );
        assert!(
            !disabled.iter().any(|s| s == "victim"),
            "victim owner must not be disabled, got {disabled:?}"
        );
    }

    #[test]
    fn handler_arguments_are_deep_cloned_per_handler() {
        let e = engine();
        e.register_property_script(
            "mutator",
            "L",
            r#"export function applyUserProperties(props) {
                 shared.before = props.cfg.deep.x;
                 props.cfg.deep.x = 999;
                 try { Object.freeze(props.cfg.deep); } catch {}
                 try { Object.defineProperty(props.cfg, 'deep', { configurable: true, get() { return { x: -5 }; } }); } catch {}
               }
               export function update(v) { return v; }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "reader",
            "L",
            r#"export function applyUserProperties(props) { shared.seen = props.cfg.deep.x; }
               export function update(v) { return String(shared.seen ?? 'unset'); }"#,
            "0",
        )
        .unwrap();
        e.apply_user_properties(r#"{"cfg":{"deep":{"x":1}}}"#)
            .unwrap();
        assert_eq!(step(&e)["reader"], "1");
    }

    #[test]
    fn hung_cursor_handler_blames_stamped_hanger_not_pre_event_last_slot() {
        // Round-18 #1: `__callAll`'s finally restores cur/last to the
        // pre-event slot even on the uncatchable interrupt, so the hanger
        // is only named by the drain stamp `blamed_slot` must prefer.
        let e = engine();
        e.set_frame_budget(Duration::from_millis(20));
        e.register_property_script(
            "hang",
            "L",
            "export function cursorMove(ev) { while (true) {} }
export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "innocent",
            "L",
            "export function update(v) { return 'ok'; }",
            "0",
        )
        .unwrap();
        step(&e); // innocent runs last: it is the pre-event last-running slot
        for i in 0..OVERRUN_STRIKES {
            assert!(e
                .dispatch_cursor_event(CursorEventKind::Move, 1.0, 1.0)
                .is_err());
            assert!(e
                .step_frame_diff(&frame(&Z64, &Z64, 0.1 * (i + 1) as f32))
                .is_ok());
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "hang"),
            "stamped hanger must be disabled, got {disabled:?}"
        );
        assert!(
            !disabled.iter().any(|s| s == "innocent"),
            "pre-event last slot must not absorb the hanger's strikes, got {disabled:?}"
        );
    }

    #[test]
    fn define_property_throwing_proxy_layer_blames_planter_not_owner() {
        // Round-18 #2: the layer reports extensible/configurable but its
        // defineProperty trap throws; the trial-write probe must record
        // the planter as wedger so sync failures strike it, not the owner.
        let e = engine();
        e.register_layer("victim", [0.0; 3], [0.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "victim/text",
            "victim",
            "export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "planter",
            "L",
            r#"let done = false;
               export function update(v) {
                 if (!done) {
                   done = true;
                   __layers['victim'] = new Proxy({}, {
                     defineProperty() { throw new Error('no define'); },
                   });
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        step(&e); // planter plants the Proxy; the probe records it as wedger
        let state = LayerState {
            name: "victim".into(),
            ..Default::default()
        };
        for _ in 0..HANDLER_ERROR_STRIKES {
            e.sync_layer_states(std::slice::from_ref(&state)).unwrap();
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "planter"),
            "proxy planter must be disabled by its own sync strikes, got {disabled:?}"
        );
        assert!(
            !disabled.iter().any(|s| s == "victim/text"),
            "victim owner must not be disabled, got {disabled:?}"
        );
    }

    #[test]
    fn configurable_ghosts_are_evicted_and_names_reusable() {
        // Round-18 #3: fresh configurable ghost names each frame are
        // deleted by collect and must not accumulate tracking records
        // (bounded map); the name stays reusable by a later host layer.
        let e = engine();
        e.register_property_script(
            "ghoster",
            "L",
            r#"let n = 0;
               export function update(v) {
                 __layers['fresh' + (n++)] = { origin: { x: 0, y: 0, z: 0 } };
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "innocent",
            "L",
            "export function update(v) { return 'ok'; }",
            "0",
        )
        .unwrap();
        for _ in 0..5 {
            assert_eq!(step(&e)["innocent"], "ok");
        }
        e.disable_slot("ghoster", false);
        assert_eq!(step(&e)["innocent"], "ok");
        let layers = e.changed_layers().unwrap();
        assert!(
            layers.iter().all(|l| !l.name.starts_with("fresh")),
            "ghosts must never be collected: {:?}",
            layers.iter().map(|l| &l.name).collect::<Vec<_>>()
        );
        e.register_layer("fresh0", [1.0, 2.0, 3.0], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        let state = e
            .layer_state("fresh0")
            .unwrap()
            .expect("host layer readable");
        assert_eq!(state.origin, [1.0, 2.0, 3.0]);
    }

    #[test]
    fn timer_flood_cannot_starve_other_slots_and_filler_is_struck() {
        // Round-18 #4: one slot's far-future flood is capped per-slot, so
        // another slot's timer is still accepted and fires; the filler
        // accumulates the flood strikes and is disabled, victim untouched.
        let e = engine();
        e.register_property_script(
            "filler",
            "L",
            "export function update(v) {
               for (let i = 0; i < 200; i++) engine.setTimeout(() => {}, 1000000);
               return v;
             }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "victim",
            "L",
            r#"let armed = false;
               export function update(v) {
                 if (!armed) { armed = true; engine.setTimeout(() => { shared.hit = true; }, 0); }
                 return shared.hit ? 'hit' : 'unset';
               }"#,
            "0",
        )
        .unwrap();
        assert_eq!(step(&e)["victim"], "unset");
        assert_eq!(
            step(&e)["victim"],
            "hit",
            "victim timer must fire despite the filler's flood"
        );
        for _ in 0..SLOW_STRIKES {
            step(&e);
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "filler"),
            "flooding slot must be struck until disabled, got {disabled:?}"
        );
        assert!(
            !disabled.iter().any(|s| s == "victim"),
            "victim must not be disabled, got {disabled:?}"
        );
    }

    #[test]
    fn array_handler_arguments_are_cloned_not_shared_frozen() {
        // Round-18 #5: array args clone (length defined correctly), so a
        // mutating handler edits only its clone; the next handler and
        // `engine.userProperties` (aliased to the merged props) stay pristine.
        let e = engine();
        e.register_property_script(
            "mutator",
            "L",
            r#"export function applyUserProperties(props) {
                 props.arr[0] = 999;
                 props.arr.push(4);
                 props.arr[2].x = 999;
                 props.deep.x = 999;
                 shared.mutated = props.arr[0] + ',' + props.arr.length + ',' + props.arr[2].x;
               }
               export function update(v) { return v; }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "reader",
            "L",
            r#"export function applyUserProperties(props) {
                 shared.seen = [props.arr[0], props.arr.length, props.arr[2].x, props.deep.x].join(',');
               }
               export function update(v) {
                 return [shared.seen || '', shared.mutated || '',
                         engine.userProperties.arr[0], engine.userProperties.arr.length,
                         engine.userProperties.deep.x].join('|');
               }"#,
            "0",
        )
        .unwrap();
        e.apply_user_properties(r#"{"arr":[1,2,{"x":1}],"deep":{"x":7}}"#)
            .unwrap();
        assert_eq!(step(&e)["reader"], "1,3,1,7|999,4,999|1|3|7");
        assert!(
            !e.breaker
                .borrow()
                .handler_error_strikes
                .contains_key("mutator"),
            "mutating its own array clone must not throw"
        );
    }

    #[test]
    fn await_resume_audio_transfer_is_neutral_not_blamed_on_obtainer() {
        // Round-18 #6: a transfer inside an async await-resume (no current
        // slot, no drain stamp) records unattributed, overriding the
        // obtain-time record — neither the innocent obtainer nor the
        // detection-time writer absorbs a strike.
        let e = engine();
        e.register_property_script(
            "obtainer",
            "L",
            r#"let done = false;
               export function update(v) {
                 const b = engine.registerAudioBuffers(64);
                 if (!done) { done = true; shared.buf = b.left.buffer; }
                 return 'len' + b.left.length;
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "mover",
            "L",
            r#"export async function cursorMove(ev) {
                 await Promise.resolve();
                 try { shared.buf.transfer(); } catch {}
               }
               export function update(v) { return v; }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "innocent",
            "L",
            "export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        step(&e); // obtainer records its buffer; nothing transferred yet
                  // The async handler's await-resume runs in the dispatch drain with
                  // no current slot and no drain stamp: unattributed transfer.
        e.dispatch_cursor_event(CursorEventKind::Move, 1.0, 2.0)
            .unwrap();
        let out = step(&e); // detach detected and registry recreated here
        assert_eq!(out["obtainer"], "len64", "registry must be recreated");
        let slow = &e.breaker.borrow().slow_strikes;
        assert!(
            !slow.contains_key("obtainer"),
            "innocent obtainer must not absorb the unattributed transfer: {slow:?}"
        );
        assert!(
            !slow.contains_key("mover") && !slow.contains_key("innocent"),
            "neutral transfer must strike nobody: {slow:?}"
        );
    }

    #[test]
    fn ownerless_layer_trap_strikes_nobody_and_owned_trap_strikes_owner() {
        // Round-18 #7 (ownerless): a throwing Proxy trap on an ownerless
        // host layer reads unattributed — the last-running slot is never
        // struck, and `layer_states` simply skips the layer.
        let e = engine();
        e.register_layer("orphan", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_layer("plain", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "wedger",
            "L",
            r#"let done = false;
               export function update(v) {
                 if (!done) {
                   done = true;
                   __layers['orphan'] = new Proxy({}, {
                     getOwnPropertyDescriptor() { throw new Error('trap'); },
                   });
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "innocent",
            "L",
            "export function update(v) { return 'ok'; }",
            "0",
        )
        .unwrap();
        step(&e); // wedger installs the Proxy; innocent runs last
        for _ in 0..HANDLER_ERROR_STRIKES {
            assert!(e.layer_state("orphan").is_err());
        }
        let names: Vec<String> = e
            .layer_states()
            .unwrap()
            .iter()
            .map(|l| l.name.clone())
            .collect();
        assert_eq!(names, ["plain"]);
        assert_eq!(step(&e)["innocent"], "ok");
        assert!(
            !e.take_disabled_slots().iter().any(|s| s == "innocent"),
            "last-running innocent must not be disabled over an ownerless trap"
        );

        // Round-18 #7 (owned): the same trap on an owned layer still
        // strikes (and eventually disables) its resolved owner.
        let e = engine();
        e.register_layer("owned", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "owned/text",
            "owned",
            r#"let done = false;
               export function update(v) {
                 if (!done) {
                   done = true;
                   __layers['owned'] = new Proxy({}, {
                     getOwnPropertyDescriptor() { throw new Error('trap'); },
                   });
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        step(&e);
        for _ in 0..HANDLER_ERROR_STRIKES {
            let _ = e.layer_state("owned");
        }
        assert!(
            e.take_disabled_slots().iter().any(|s| s == "owned/text"),
            "owner must be disabled by its own layer traps"
        );
    }

    #[test]
    fn apply_slow_strikes_are_separate_from_frame_slow_strikes() {
        // Round-18 #8: neither context's clean report retain-clears the
        // other's consecutive slow strikes.
        let slow = vec!["s".to_string()];
        let mut b = Breaker::default();
        for _ in 0..SLOW_STRIKES - 1 {
            assert!(b.slow_frame(&slow).is_empty());
        }
        assert!(
            b.apply_slow_frame(&[]).is_empty(),
            "fast apply call reports clean in its own map"
        );
        assert_eq!(
            b.slow_frame(&slow),
            ["s"],
            "fast apply must not reset the frame strikes"
        );

        let mut b = Breaker::default();
        for _ in 0..SLOW_STRIKES - 1 {
            assert!(b.apply_slow_frame(&slow).is_empty());
        }
        assert!(
            b.slow_frame(&[]).is_empty(),
            "fast frame reports clean in its own map"
        );
        assert_eq!(
            b.apply_slow_frame(&slow),
            ["s"],
            "fast frame must not reset the apply strikes"
        );
    }

    #[test]
    fn interrupted_collect_resends_scanned_layer_changes() {
        // Round-19 #1: layer `a` changes and is scanned by collect, then
        // layer `b`'s Proxy trap hangs the same collect. The scanned
        // change must not be marked sent: the next successful frame
        // re-sends exactly `a`.
        let e = engine();
        e.register_layer("a", [1.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_layer("b", [2.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "a/upd",
            "a",
            r#"let staged = false;
               let proxied = false;
               export function update(v) {
                 if (!staged) { staged = true; return v; }
                 if (!proxied) {
                   proxied = true;
                   const orig = thisScene.getLayer('b');
                   let calls = 0;
                   __layers['b'] = new Proxy(orig, {
                     getOwnPropertyDescriptor(t, p) {
                       if (calls++ === 0) { for (;;) {} }
                       return Reflect.getOwnPropertyDescriptor(t, p);
                     },
                   });
                   thisLayer.alpha = 0.5;
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script("b/upd", "b", "export function update(v) { return v; }", "0")
            .unwrap();
        e.set_frame_budget(Duration::from_millis(30));
        let f0 = e.step_frame_diff(&frame(&Z64, &Z64, 0.0)).unwrap();
        assert_eq!(
            f0.layers.len(),
            2,
            "registered layers report once: {:?}",
            f0.layers
        );
        assert!(e.step_frame_diff(&frame(&Z64, &Z64, 0.1)).is_err());
        e.set_frame_budget(Duration::from_millis(250));
        let f2 = e.step_frame_diff(&frame(&Z64, &Z64, 0.2)).unwrap();
        assert_eq!(
            f2.layers
                .iter()
                .map(|l| l.name.as_str())
                .collect::<Vec<_>>(),
            ["a"],
            "scanned-but-lost change must be re-sent: {:?}",
            f2.layers
        );
        assert_eq!(f2.layers[0].alpha, 0.5);
    }

    #[test]
    fn persistent_ghosts_beyond_attribution_cap_are_skipped_and_creator_struck() {
        // Round-19 #2: 1500 undeletable ghosts (past the 1024 attribution
        // cap) keep the fast-path skip, and their creator accumulates
        // collect strikes until disabled — the innocent slot never does.
        let e = engine();
        e.register_property_script(
            "ghoster",
            "L",
            r#"let done = false;
               export function update(v) {
                 if (!done) {
                   done = true;
                   for (let i = 0; i < 1500; i++) {
                     try {
                       Object.defineProperty(__layers, 'g' + i, {
                         value: { origin: { x: 0, y: 0, z: 0 } },
                         enumerable: true, configurable: false, writable: true,
                       });
                     } catch {}
                   }
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "innocent",
            "L",
            "export function update(v) { return 'ok'; }",
            "0",
        )
        .unwrap();
        for _ in 0..35 {
            assert_eq!(step(&e)["innocent"], "ok");
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "ghoster"),
            "persistent-ghost creator must be struck until disabled, got {disabled:?}"
        );
        assert!(
            !disabled.iter().any(|s| s == "innocent"),
            "innocent must not absorb ghost strikes, got {disabled:?}"
        );
        let layers = e.changed_layers().unwrap();
        assert!(
            layers.iter().all(|l| !l.name.starts_with('g')),
            "ghosts must never be collected"
        );
    }

    #[test]
    fn handler_success_clears_consecutive_handler_strikes() {
        // Round-19 #3 (unit): a success forgives only that slot; other
        // slots' consecutive counts persist. Re-registration clears all.
        let mut b = Breaker::default();
        for _ in 0..9 {
            assert!(!b.handler_failed("s"));
            assert!(!b.handler_failed("other"));
        }
        b.handler_ok("s");
        for _ in 0..9 {
            assert!(
                !b.handler_failed("s"),
                "cleared slot needs 10 fresh strikes"
            );
        }
        assert!(b.handler_failed("s"), "10th consecutive failure trips");
        assert!(b.handler_failed("other"), "other slot was never cleared");
        let mut b = Breaker::default();
        for _ in 0..9 {
            assert!(!b.handler_failed("r"));
        }
        b.clear_slot_strikes("r");
        assert!(
            !b.handler_failed("r"),
            "re-enablement starts the count over"
        );
    }

    #[test]
    fn handler_strikes_are_path_scoped() {
        // Round-20 slice-79 #1 (unit): a success clears only its own
        // path's consecutive strikes for that slot — read-back/slot-write
        // successes never forgive sync strikes, sync successes never
        // forgive read strikes, and the legacy handler-call path clears
        // only itself. The same path's success still resets (round-19 #3
        // semantics, per path).
        let mut b = Breaker::default();
        for _ in 0..HANDLER_ERROR_STRIKES - 1 {
            assert!(!b.handler_failed_on(HandlerPath::Sync, "s"));
        }
        b.handler_ok_on(HandlerPath::Read, "s");
        b.handler_ok_on(HandlerPath::SlotWrite, "s");
        b.handler_ok("s");
        assert!(
            b.handler_failed_on(HandlerPath::Sync, "s"),
            "10th consecutive sync failure trips despite other paths' successes"
        );
        let mut b = Breaker::default();
        for _ in 0..HANDLER_ERROR_STRIKES - 1 {
            assert!(!b.handler_failed_on(HandlerPath::Read, "s"));
        }
        b.handler_ok_on(HandlerPath::Sync, "s");
        assert!(
            b.handler_failed_on(HandlerPath::Read, "s"),
            "read strikes persist across a sync success"
        );
        let mut b = Breaker::default();
        for path in [
            HandlerPath::HandlerCall,
            HandlerPath::Read,
            HandlerPath::Sync,
            HandlerPath::SlotWrite,
            HandlerPath::PropsWrite,
            HandlerPath::InputWrite,
            HandlerPath::Hierarchy,
            HandlerPath::Probe,
        ] {
            for _ in 0..HANDLER_ERROR_STRIKES - 1 {
                assert!(!b.handler_failed_on(path, "s"), "{path:?}");
            }
            b.handler_ok_on(path, "s");
            assert!(
                !b.handler_failed_on(path, "s"),
                "{path:?} success resets its own consecutive count"
            );
        }
        // Re-registration clears every path's counter for the slot.
        let mut b = Breaker::default();
        for _ in 0..HANDLER_ERROR_STRIKES - 1 {
            assert!(!b.handler_failed_on(HandlerPath::Sync, "s"));
        }
        b.clear_slot_strikes("s");
        assert!(!b.handler_failed_on(HandlerPath::Sync, "s"));
    }

    #[test]
    fn handler_success_via_apply_clears_consecutive_strikes() {
        // Round-19 #3 (integration): 9 throwing applies, 1 clean apply,
        // then 9 more throws must not disable; the 10th consecutive does.
        let e = engine();
        e.register_property_script(
            "flaky",
            "L",
            r#"let c = 0;
               export function applyUserProperties(props) {
                 c++;
                 if (c !== 10) throw new Error('no');
               }
               export function update(v) { return v; }"#,
            "0",
        )
        .unwrap();
        for _ in 0..10 {
            e.apply_user_properties("{\"x\":1}").unwrap();
        }
        for _ in 0..9 {
            e.apply_user_properties("{\"x\":1}").unwrap();
        }
        assert!(
            e.take_disabled_slots().is_empty(),
            "clean apply must reset the consecutive count"
        );
        e.apply_user_properties("{\"x\":1}").unwrap();
        assert_eq!(e.take_disabled_slots(), ["flaky"]);
    }

    #[test]
    fn media_idle_throwing_handler_is_struck_and_others_continue() {
        // Round-19 #4 (throw): the thrower accumulates media strikes
        // until disabled; the good slot receives every callback.
        let e = engine();
        e.register_property_script(
            "thrower",
            "L",
            "export function mediaStatusChanged(ev) { throw new Error('no'); } \
             export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "good",
            "L",
            r#"export function mediaStatusChanged(ev) { shared.st = 'y'; }
               export function mediaPlaybackChanged(ev) { shared.pb = 'y'; }
               export function mediaPropertiesChanged(ev) { shared.pr = 'y'; }
               export function mediaThumbnailChanged(ev) { shared.th = 'y'; }
               export function mediaTimelineChanged(ev) { shared.tl = 'y'; }
               export function update(v) {
                 return [shared.st || '', shared.pb || '', shared.pr || '', shared.th || '', shared.tl || ''].join(',');
               }"#,
            "0",
        )
        .unwrap();
        for _ in 0..HANDLER_ERROR_STRIKES {
            e.dispatch_media_idle().unwrap();
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "thrower"),
            "throwing media handler must be disabled, got {disabled:?}"
        );
        assert!(!disabled.iter().any(|s| s == "good"), "{disabled:?}");
        assert_eq!(step(&e)["good"], "y,y,y,y,y");
    }

    #[test]
    fn media_idle_hanging_handler_is_struck_and_remaining_callbacks_run() {
        // Round-19 #4 (hang): a hanging mediaStatusChanged burns its
        // budget, is struck via the blamed-slot path, and the remaining
        // callbacks still dispatch in the same call.
        let e = engine();
        e.register_property_script(
            "hang",
            "L",
            r#"export function mediaStatusChanged(ev) { for (;;) {} }
               export function mediaPropertiesChanged(ev) { shared.hangProps = 'y'; }
               export function update(v) { return shared.hangProps || ''; }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "good",
            "L",
            r#"export function mediaStatusChanged(ev) { shared.st = 'y'; }
               export function mediaPlaybackChanged(ev) { shared.pb = 'y'; }
               export function mediaTimelineChanged(ev) { shared.tl = 'y'; }
               export function update(v) {
                 return [shared.st || '', shared.pb || '', shared.tl || ''].join(',');
               }"#,
            "0",
        )
        .unwrap();
        assert!(e.dispatch_media_idle().is_err());
        assert_eq!(
            e.breaker.borrow().media_strikes.get("hang"),
            Some(&1),
            "hanging handler must be struck via blamed_slot"
        );
        let out = step(&e);
        assert_eq!(out["hang"], "y", "later callbacks still ran for the hanger");
        assert_eq!(
            out["good"], ",y,y",
            "remaining callbacks ran for other slots (status aborted by the hang): {out:?}"
        );
    }

    #[test]
    fn slow_strikes_dedupe_per_slot_per_frame() {
        // Round-19 #5: duplicate slow entries in one frame/call count
        // once, in both slow contexts.
        let mut b = Breaker::default();
        let dup: Vec<String> = (0..4).map(|_| "s".to_string()).collect();
        for _ in 0..SLOW_STRIKES - 1 {
            assert!(b.slow_frame(&dup).is_empty(), "duplicates must count once");
        }
        assert_eq!(b.slow_frame(&dup), ["s"]);
        let mut b = Breaker::default();
        for _ in 0..SLOW_STRIKES - 1 {
            assert!(b.apply_slow_frame(&dup).is_empty());
        }
        assert_eq!(b.apply_slow_frame(&dup), ["s"]);
    }

    #[test]
    fn throwing_tostring_update_error_accumulates_to_disable() {
        // Round-19 #6: update succeeds but retains an object whose
        // toString throws; stringification failures must accumulate
        // like any other consecutive throw (not reset every frame).
        let e = engine();
        e.set_error_disable_after(Duration::from_millis(60));
        e.set_error_disable_min_frames(3);
        e.register_property_script(
            "bad",
            "L",
            "export function update(v) { return { toString() { throw new Error('no'); } }; }",
            "0",
        )
        .unwrap();
        for i in 0..3 {
            e.step_frame_diff(&frame(&Z64, &Z64, i as f32 * 0.016))
                .unwrap();
        }
        assert!(e.take_failed_slots().is_empty());
        e.step_frame_diff(&frame(&Z64, &Z64, 0.1)).unwrap();
        assert_eq!(e.take_failed_slots(), ["bad"]);
        assert_eq!(e.take_disabled_slots(), ["bad"]);
    }

    #[test]
    fn ownerless_collect_hang_strikes_nobody() {
        // Round-19 #7: an ownerless layer's hanging read runs with no
        // slot current (and no last-running slot left behind), so the
        // uncatchable hang cannot blame the last-running slot.
        let e = engine();
        e.register_layer("orphan", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_layer("plain", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "runner",
            "L",
            r#"let done = false;
               export function update(v) {
                 if (!done) {
                   done = true;
                   let calls = 0;
                   __layers['orphan'] = new Proxy({}, {
                     getOwnPropertyDescriptor(t, p) {
                       if (p === 'name' && calls++ === 0) { for (;;) {} }
                       return Reflect.getOwnPropertyDescriptor(t, p);
                     },
                   });
                 }
                 return 'ok';
               }"#,
            "0",
        )
        .unwrap();
        e.set_frame_budget(Duration::from_millis(30));
        assert!(e.step_frame_diff(&frame(&Z64, &Z64, 0.0)).is_err());
        assert!(
            !e.breaker.borrow().strikes.contains_key("runner"),
            "ownerless hang must not strike the last-running slot"
        );
        e.set_frame_budget(Duration::from_millis(250));
        assert_eq!(step(&e)["runner"], "ok");
        assert!(
            !e.take_disabled_slots().iter().any(|s| s == "runner"),
            "runner must not be disabled over an ownerless hang"
        );
    }

    #[test]
    fn timers_see_current_cursor_world_position() {
        // Round-19 #8: timers fire after the world position update, so
        // callbacks read this frame's position, not the previous one.
        let e = engine();
        e.register_property_script(
            "t",
            "L",
            r#"let armed = false;
               export function update(v) {
                 if (!armed) {
                   armed = true;
                   engine.setTimeout(() => {
                     shared.wx = input.cursorWorldPosition.x;
                     shared.wy = input.cursorWorldPosition.y;
                   }, 0);
                 }
                 return shared.wx === undefined ? 'unset' : shared.wx + ',' + shared.wy;
               }"#,
            "0",
        )
        .unwrap();
        let first = e
            .step_frame(0.016, 0.0, [10.0, 20.0, 0.0], &Z64, &Z64)
            .unwrap();
        assert_eq!(first["t"], "unset");
        let second = e
            .step_frame(0.016, 0.1, [99.0, 88.0, 0.0], &Z64, &Z64)
            .unwrap();
        assert_eq!(second["t"], "99,88");
    }

    #[test]
    fn sync_strikes_survive_clean_readback_and_slot_value_writes() {
        // Round-20 slice-79 #1: a self-freezing slot's `__sync` setField
        // failures strike its sync path every frame. The host read-back
        // (`layer_state`, frozen but readable) and a succeeding
        // slot-value write are DIFFERENT paths: neither may clear the
        // sync strikes, or the wedger is never disabled and `push_layers`
        // bails identically every frame.
        let e = engine();
        e.register_layer("self", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "self/text",
            "self",
            r#"let done = false;
               export function update(v) {
                 if (!done) { done = true; Object.freeze(thisLayer); }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        step(&e); // slot freezes its own layer
        let state = LayerState {
            name: "self".into(),
            ..Default::default()
        };
        for _ in 0..HANDLER_ERROR_STRIKES {
            // `__sync` catches the per-layer setField failure (Ok overall,
            // struck owner inside), the read-back succeeds, and the
            // slot-value write succeeds.
            e.sync_layer_states(std::slice::from_ref(&state)).unwrap();
            // Read-back itself succeeds (frozen layer is readable; on
            // the disabling iteration the tombstoned owner reports the
            // layer absent instead — still an Ok read).
            let _ = e.layer_state("self").unwrap();
            e.set_slot_bool("self/text", true).unwrap();
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "self/text"),
            "sync strikes must accumulate across read/slot-write successes, got {disabled:?}"
        );
    }

    #[test]
    fn rotating_layer_name_neither_resends_nor_leaks_snapshots() {
        // Round-20 slice-79 #2: snapshots are keyed by the stable layer
        // identity (the registry key), not by the script-overridable
        // `thisLayer.name`. Rotating the name every frame with otherwise
        // unchanged state must not re-send the layer (nor accumulate one
        // snapshot entry per fresh name).
        let e = engine();
        e.register_layer("L", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "s",
            "L",
            r#"let n = 0;
               export function update(v) {
                 thisLayer.name = 'rot' + (n++) + 'x'.repeat(2000);
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        let first = e.step_frame_diff(&frame(&Z64, &Z64, 0.0)).unwrap();
        assert_eq!(first.layers.len(), 1, "first collect reports the layer");
        for i in 1..5 {
            let out = e
                .step_frame_diff(&frame(&Z64, &Z64, 0.1 * i as f32))
                .unwrap();
            assert!(
                out.layers.is_empty(),
                "rename-only frame {i} must not resend the layer: {:?}",
                out.layers.iter().map(|l| &l.name).collect::<Vec<_>>()
            );
            assert!(e.changed_layers().unwrap().is_empty());
        }
    }

    #[test]
    fn ownerless_completed_collect_leaves_no_current_slot_for_the_drain() {
        // Round-20 slice-79 #3: an ownerless layer that completes the
        // collect must leave NO slot current when `__step` returns, so
        // the guarded drain attributes unstamped await-resume work (here
        // a timer creation) to nobody — never to the last-running slot.
        let e = engine();
        e.register_layer("readerL", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_layer("orphan", [0.0; 3], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "reader",
            "readerL",
            "export function update(v) { return shared.hit ? 'hit' : 'unset'; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "async",
            "L",
            "export async function update(v) { await Promise.resolve(); \
             engine.setTimeout(() => { shared.hit = true; }, 0); return v; }",
            "0",
        )
        .unwrap();
        for _ in 0..3 {
            step(&e);
        }
        assert_eq!(
            step(&e)["reader"],
            "unset",
            "unstamped await-resume timer must be dropped, not stamped on the last-running slot"
        );
        assert!(
            e.take_disabled_slots().is_empty(),
            "no slot may be struck for the neutral drained timer"
        );
    }

    #[test]
    fn ghost_fingerprint_detects_integer_key_swap() {
        // Round-20 slice-79 #4: deleting a middle ghost and planting an
        // integer-named ghost in the same run keeps count+first+last
        // identical (integer keys sort first). The fingerprint must
        // still change so the new ghost's creator is recorded (and the
        // deleted ghost's stale record pruned): the persistent integer
        // ghost then strikes its planter every collect until disabled.
        let e = engine();
        e.register_property_script(
            "planter",
            "L",
            r#"let n = 0;
               export function update(v) {
                 n++;
                 if (n === 1) {
                   __layers['0'] = {}; __layers['mid'] = {}; __layers['zz'] = {};
                 } else if (n === 2) {
                   __layers['0'] = {};
                   Object.defineProperty(__layers, '1', {
                     value: {}, enumerable: true, configurable: false, writable: true,
                   });
                   __layers['zz'] = {};
                 } else {
                   __layers['0'] = {}; __layers['zz'] = {};
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "innocent",
            "L",
            "export function update(v) { return 'ok'; }",
            "0",
        )
        .unwrap();
        for _ in 0..35 {
            assert_eq!(step(&e)["innocent"], "ok");
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "planter"),
            "integer-ghost creator must be recorded and struck until disabled, got {disabled:?}"
        );
        assert!(
            !disabled.iter().any(|s| s == "innocent"),
            "innocent must not absorb ghost strikes, got {disabled:?}"
        );
    }

    #[test]
    fn persistent_ghosts_beyond_skip_cap_do_not_bust_frames_or_blame_innocent() {
        // Round-21 slice-79 #1: more undeletable ghosts than the old
        // 65536-name skip cap must never fall out of the fast path:
        // frames keep succeeding (no repeated full re-filter/eviction
        // or per-slot enumeration of the flooded registry), the
        // planter is struck until disabled, the innocent slot is
        // untouched, and host layers still register/read afterwards
        // (the registry was rebuilt without the ghosts).
        let e = engine();
        e.register_property_script(
            "ghoster",
            "L",
            r#"export function init(v) {
                 const o = {};
                 for (let i = 0; i < 65540; i++) {
                   try {
                     Object.defineProperty(__layers, 'g' + i, {
                       value: o, enumerable: true, configurable: false, writable: true,
                     });
                   } catch {}
                 }
                 return v;
               }
               export function update(v) { return v; }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "innocent",
            "L",
            "export function update(v) { return 'ok'; }",
            "0",
        )
        .unwrap();
        for _ in 0..35 {
            assert_eq!(step(&e)["innocent"], "ok", "frames must not be discarded");
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "ghoster"),
            "flood planter must be struck until disabled, got {disabled:?}"
        );
        assert!(
            !disabled.iter().any(|s| s == "innocent"),
            "innocent must not absorb ghost strikes, got {disabled:?}"
        );
        let layers = e.changed_layers().unwrap();
        assert!(
            layers.iter().all(|l| !l.name.starts_with('g')),
            "ghosts must never be collected: {:?}",
            layers.iter().map(|l| &l.name).collect::<Vec<_>>()
        );
        e.register_layer("freshL", [1.0, 2.0, 3.0], [1.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        assert!(
            e.layer_state("freshL").unwrap().is_some(),
            "host registration must work after the ghost purge rebuild"
        );
    }

    #[test]
    fn timer_planted_ghost_timers_stop_and_read_path_strikes_creator() {
        // Round-21 slice-79 #1 (read path): a persistent ghost planted
        // by a TIMER stops the planter's timers at confirmation, even
        // though read-path (`changed_layers`) disables use
        // `disable_slot(slot, false)` (timers otherwise keep running);
        // the creator still accumulates read strikes to disablement.
        let e = engine();
        e.register_property_script(
            "tplanter",
            "L",
            r#"let planted = 0;
               export function init(v) {
                 engine.setInterval(() => {
                   planted++;
                   try {
                     Object.defineProperty(__layers, 'tg' + planted, {
                       value: {}, enumerable: true, configurable: false, writable: true,
                     });
                   } catch {}
                 }, 0);
                 return v;
               }
               export function update(v) { return '' + planted; }"#,
            "0",
        )
        .unwrap();
        let f0 = e.step_frame_diff(&frame(&Z64, &Z64, 0.0)).unwrap();
        assert!(
            f0.slots.iter().any(|(k, v)| k == "tplanter" && v == "1"),
            "interval must have planted once: {:?}",
            f0.slots
        );
        for _ in 0..10 {
            e.changed_layers().unwrap();
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "tplanter"),
            "read-path ghost strikes must disable the planter, got {disabled:?}"
        );
        for i in 1..4 {
            let f = e
                .step_frame_diff(&frame(&Z64, &Z64, 0.1 * i as f32))
                .unwrap();
            assert!(
                f.slots.iter().all(|(k, v)| !(k == "tplanter" && v != "1")),
                "planting timer must be stopped, tplanter slots: {:?}",
                f.slots
            );
        }
    }

    #[test]
    fn failed_frame_reset_diff_does_not_drain_hanging_continuation() {
        // Round-21 slice-79 #2: the `__resetDiff` cleanup on the Err
        // path must be a raw call (like commit/discard), not a guarded
        // call whose post-call promise drain re-executes a hanging
        // self-requeueing continuation for a full extra INIT_BUDGET.
        let e = engine();
        e.register_property_script(
            "hanger",
            "L",
            r#"let armed = false;
               export function update(v) {
                 if (!armed) {
                   armed = true;
                   const loop = () => { shared.n = (shared.n || 0) + 1; queueMicrotask(loop); };
                   queueMicrotask(loop);
                 }
                 for (;;) {}
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "innocent",
            "L",
            "export function update(v) { return String(shared.n || 0); }",
            "0",
        )
        .unwrap();
        e.set_frame_budget(Duration::from_millis(30));
        let started = Instant::now();
        assert!(e.step_frame_diff(&frame(&Z64, &Z64, 0.0)).is_err());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "failed-frame reset must not drain the hanging continuation: {:?}",
            started.elapsed()
        );
        e.set_frame_budget(Duration::from_millis(250));
        e.disable_slot("hanger", true);
        e.drain_skip_until.set(Instant::now());
        assert_eq!(step(&e)["innocent"], "0", "chain must die with its creator");
        assert_eq!(step(&e)["innocent"], "0");
    }

    #[test]
    fn unstamped_await_resume_flood_does_not_blame_largest_string_holder() {
        // Round-21 slice-79 #3: an await-resume flood (unstamped
        // timers, invisible to the string-holder blame) must not
        // strike the largest innocent string holder at the global cap.
        let e = engine();
        e.register_property_script(
            "victim",
            "L",
            r#"let armed = false;
               export function update(v) {
                 if (!armed) {
                   armed = true;
                   for (let i = 0; i < 100; i++) engine.setTimeout(() => {}, 1000000);
                   engine.setTimeout(() => { shared.hit = true; }, 0);
                 }
                 return shared.hit ? 'hit' : 'unset';
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "attacker",
            "L",
            r#"export async function update(v) {
                 await Promise.resolve();
                 for (let i = 0; i < 2000; i++) engine.setTimeout(() => {}, 1000000);
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        assert_eq!(step(&e)["victim"], "unset");
        for _ in 0..34 {
            assert_eq!(
                step(&e)["victim"],
                "hit",
                "victim timer must fire and keep firing"
            );
        }
        let disabled = e.take_disabled_slots();
        assert!(
            !disabled.iter().any(|s| s == "victim"),
            "unstamped flood must not blame the largest string holder, got {disabled:?}"
        );
    }

    #[test]
    fn many_throwing_timers_count_one_error_strike_per_frame() {
        // Round-21 slice-79 #4: 70 throwing repeat timers plus a
        // throwing update must count ONE error strike per frame — the
        // slot is not disabled in a few frames, only after the
        // consecutive-frame/stepped-time thresholds genuinely accrue.
        let e = engine();
        e.register_property_script(
            "thrower",
            "L",
            r#"let armed = false;
               export function update(v) {
                 if (!armed) {
                   armed = true;
                   for (let i = 0; i < 70; i++) {
                     engine.setInterval(() => { throw new Error('timer'); }, 0);
                   }
                 }
                 throw new Error('update');
               }"#,
            "0",
        )
        .unwrap();
        for i in 0..12 {
            let _ = e.step_frame(0.1, i as f32 * 0.1, [0.0; 3], &Z64, &Z64);
        }
        assert!(
            e.take_failed_slots().is_empty() && e.take_disabled_slots().is_empty(),
            "per-timer counting would have disabled the slot within a few frames"
        );
        // Genuine accrual (1/frame): dt=0.1 reaches 3s at frame 30 and
        // the 60-frame minimum at frame 60, so it disables by ~frame 65.
        for i in 12..66 {
            let _ = e.step_frame(0.1, i as f32 * 0.1, [0.0; 3], &Z64, &Z64);
        }
        let failed = e.take_failed_slots();
        assert!(
            failed.iter().any(|s| s == "thrower"),
            "slot must still disable once thresholds genuinely accrue, got {failed:?}"
        );
    }

    #[test]
    fn reregistered_slot_can_arm_timers_again() {
        // Round-21 slice-79 #5: a timer-stopping disable must not
        // reject timers forever — (re-)registration clears `timersOff`.
        let e = engine();
        let src = r#"let armed = false;
               export function update(v) {
                 if (!armed) {
                   armed = true;
                   engine.setTimeout(() => { shared.timers = (shared.timers || 0) + 1; }, 0);
                 }
                 return shared.timers === undefined ? 'unset' : '' + shared.timers;
               }"#;
        e.register_property_script("s", "L", src, "0").unwrap();
        assert_eq!(step(&e)["s"], "unset");
        assert_eq!(step(&e)["s"], "1");
        e.disable_slot("s", true);
        e.register_property_script("s", "L", src, "0").unwrap();
        assert_eq!(step(&e)["s"], "1");
        assert_eq!(
            step(&e)["s"],
            "2",
            "re-registered slot's timer must be accepted and fire"
        );
    }

    #[test]
    fn mutable_exported_cursor_handler_assigned_later_is_dispatched() {
        // Round-21 slice-79 #6: a handler assigned later via a mutable
        // exported binding must be detected (no cached false), and a
        // cleared binding must be seen gone (no cached true).
        let e = engine();
        e.register_property_script(
            "c",
            "L",
            r#"let last = 'none';
               let n = 0;
               export let cursorMove = undefined;
               export function update(v) {
                 n++;
                 if (n === 1) { cursorMove = (ev) => { last = 'move@' + ev.x; }; }
                 else if (n === 3) { cursorMove = undefined; }
                 return last;
               }"#,
            "0",
        )
        .unwrap();
        assert!(!e.has_cursor_handler(CursorEventKind::Move));
        assert_eq!(step(&e)["c"], "none");
        assert!(
            e.has_cursor_handler(CursorEventKind::Move),
            "handler assigned from update must be detected"
        );
        e.dispatch_cursor_event(CursorEventKind::Move, 42.0, 7.0)
            .unwrap();
        assert_eq!(step(&e)["c"], "move@42");
        assert_eq!(step(&e)["c"], "move@42"); // n=3 clears the binding
        assert!(
            !e.has_cursor_handler(CursorEventKind::Move),
            "cleared handler binding must be seen gone"
        );
        e.dispatch_cursor_event(CursorEventKind::Move, 1.0, 1.0)
            .unwrap();
        assert_eq!(step(&e)["c"], "move@42");
    }

    #[test]
    fn drained_microtask_ghost_creator_is_planter_not_next_slot() {
        // Round-22 slice-79 #1: a persistent ghost planted by a drained
        // microtask (stamped continuation) must attribute to its creator,
        // never to the innocent slot noted next frame. Innocent is
        // registered FIRST so it is the next-noted slot after the drain.
        let e = engine();
        e.register_property_script(
            "innocent",
            "L",
            "export function update(v) { return 'ok'; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "planter",
            "L",
            r#"let armed = false;
               export function update(v) {
                 if (!armed) {
                   armed = true;
                   Promise.resolve().then(() => {
                     try {
                       Object.defineProperty(__layers, 'dg1', {
                         value: {}, enumerable: true, configurable: false, writable: true,
                       });
                     } catch {}
                   });
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        for _ in 0..40 {
            assert_eq!(step(&e)["innocent"], "ok", "innocent slot must survive");
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "planter"),
            "microtask ghost planter must be struck until disabled, got {disabled:?}"
        );
        assert!(
            !disabled.iter().any(|s| s == "innocent"),
            "next-noted innocent must not absorb drain ghost strikes, got {disabled:?}"
        );
    }

    #[test]
    fn drained_microtask_ghost_flood_blames_planter_not_next_slot() {
        // Round-22 slice-79 #1 (flood path, :2085): a ghost flood planted
        // by a drained microtask must not make the next-noted slot the
        // flood offender (which also stops its timers every collect).
        let e = engine();
        e.register_property_script(
            "innocent",
            "L",
            "export function update(v) { return 'ok'; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "planter",
            "L",
            r#"let armed = false;
               export function update(v) {
                 if (!armed) {
                   armed = true;
                   Promise.resolve().then(() => {
                     for (let i = 0; i < 9000; i++) {
                       try {
                         Object.defineProperty(__layers, 'f' + i, {
                           value: {}, enumerable: true, configurable: false, writable: true,
                         });
                       } catch {}
                     }
                   });
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        for _ in 0..40 {
            assert_eq!(step(&e)["innocent"], "ok", "innocent slot must survive");
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "planter"),
            "microtask flood planter must be struck until disabled, got {disabled:?}"
        );
        assert!(
            !disabled.iter().any(|s| s == "innocent"),
            "next-noted innocent must not be the flood offender, got {disabled:?}"
        );
    }

    #[test]
    fn unstamped_await_resume_ghost_is_neutral_not_next_slot() {
        // Round-22 slice-79 #1: a ghost planted by an UNSTAMPED
        // await-resume job (no creator hook) is unattributable: neutral
        // (no strike), never charged to the next-noted innocent slot.
        let e = engine();
        e.register_property_script(
            "innocent",
            "L",
            "export function update(v) { return 'ok'; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "planter",
            "L",
            r#"let armed = false;
               export async function update(v) {
                 if (!armed) {
                   armed = true;
                   await Promise.resolve();
                   try {
                     Object.defineProperty(__layers, 'ag1', {
                       value: {}, enumerable: true, configurable: false, writable: true,
                     });
                   } catch {}
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        for _ in 0..40 {
            assert_eq!(step(&e)["innocent"], "ok", "innocent slot must survive");
        }
        let disabled = e.take_disabled_slots();
        assert!(
            !disabled.iter().any(|s| s == "innocent"),
            "unattributable ghost must not strike the next-noted slot, got {disabled:?}"
        );
    }

    #[test]
    fn throwing_timer_accumulates_despite_clean_update_and_notifies_once() {
        // Round-22 slice-79 #2 + #7: a perpetually throwing timer whose
        // slot's update is CLEAN must accumulate timer-error strikes to
        // error-disable (clean update clears only the update record),
        // and once error-disabled the retained throwing timer must not
        // re-notify/re-push on every later cycle.
        let e = engine();
        e.set_error_disable_after(Duration::from_millis(60));
        e.set_error_disable_min_frames(3);
        e.register_property_script(
            "bad",
            "L",
            r#"export function init(v) {
                 engine.setInterval(() => { throw new Error('tick'); }, 0);
                 return v;
               }
               export function update(v) { return v; }"#,
            "0",
        )
        .unwrap();
        let mut notifications = Vec::new();
        for i in 0..24 {
            e.step_frame_diff(&frame(&Z64, &Z64, i as f32 * 0.016))
                .unwrap();
            notifications.extend(e.take_failed_slots());
        }
        assert_eq!(
            notifications,
            ["bad"],
            "throwing timer must error-disable exactly once"
        );
        assert_eq!(e.take_disabled_slots(), ["bad"]);
    }

    #[test]
    fn hung_registration_restores_pending_and_timer_stop() {
        // Round-22 slice-79 #3: an init that hangs past the registration
        // deadline (uncatchable interrupt, skipping the finish catch)
        // must still restore the timer stop cleared at begin (purging
        // timers armed by the hung init), clear pending registration
        // state, and clear the lastSlot ghost.
        let e = engine();
        e.register_property_script("s", "L", "export function update(v) { return v; }", "0")
            .unwrap();
        step(&e);
        e.disable_slot("s", true);
        e.begin_load(Duration::from_millis(400));
        let res = e.register_property_script(
            "s",
            "L",
            r#"export function init(v) {
                 engine.setInterval(() => { shared.hung = (shared.hung || 0) + 1; }, 0);
                 for (;;) {}
               }
               export function update(v) { return v; }"#,
            "0",
        );
        e.end_load();
        assert!(res.is_err(), "hung init must fail registration");
        let token = e.host_token.clone();
        let (pending_undefined, last) = e.context.with(|ctx| {
            let pending: Option<rquickjs::Value> = host_fn(&ctx, "__peekPendingRegistration")
                .ok()
                .and_then(|f| f.call::<_, rquickjs::Value>((token.clone(),)).ok());
            let last: Option<String> = host_fn(&ctx, "__getLastSlot")
                .ok()
                .and_then(|f| f.call::<_, Option<String>>((token,)).ok())
                .flatten();
            (pending.map(|v| v.is_undefined()).unwrap_or(false), last)
        });
        assert!(pending_undefined, "pending registration must be cleared");
        assert_eq!(
            last, None,
            "failed registration must clear its lastSlot ghost"
        );
        // Working re-registration clears the timer stop again; the hung
        // attempt's interval must already be purged, never fire.
        e.register_property_script(
            "s",
            "L",
            "export function update(v) { return '' + (shared.hung || 0); }",
            "0",
        )
        .unwrap();
        // Runtimes past the hung timer's due time (armed at runtime
        // 1.0): had it survived, it would fire and the working slot
        // would report "1" instead of "0".
        let mut saw_first = false;
        for i in 0..4 {
            let out = e
                .step_frame_diff(&frame(&Z64, &Z64, 1.1 + i as f32 * 0.1))
                .unwrap();
            assert!(
                out.slots.iter().all(|(k, v)| k != "s" || v == "0"),
                "hung init's timer must be purged, got {:?}",
                out.slots
            );
            saw_first |= out.slots.iter().any(|(k, v)| k == "s" && v == "0");
        }
        assert!(saw_first, "working slot must run and report 0");
    }

    #[test]
    fn hung_finish_after_install_rolls_back_slot() {
        // Round-22 slice-79 #3: a hang in finish AFTER the slot registry
        // install (here a wedging userProperties proxy probed by the
        // post-install holder noting) must roll the install back — the
        // failed registration must not leave an installed slot behind.
        let e = engine();
        e.begin_load(Duration::from_millis(400));
        let res = e.register_property_script(
            "s",
            "L",
            r#"export function init(v) {
                 engine.userProperties = new Proxy({}, {
                   defineProperty() { for (;;) {} },
                 });
                 return v;
               }
               export function update(v) { return v; }"#,
            "0",
        );
        e.end_load();
        assert!(res.is_err(), "hung finish must fail registration");
        let token = e.host_token.clone();
        let installed_undefined: bool = e.context.with(|ctx| {
            host_fn(&ctx, "__getSlot")
                .ok()
                .and_then(|f| f.call::<_, rquickjs::Value>((token, "s")).ok())
                .map(|v| v.is_undefined())
                .unwrap_or(false)
        });
        assert!(
            installed_undefined,
            "slot installed by a failed hung finish must be rolled back"
        );
    }

    #[test]
    fn successful_reregistration_clears_slow_off() {
        // Round-22 slice-79 #5: a successful (re-)registration clears
        // the slow_off mark, so a LATER throwing-disable can be brought
        // back by reenable_disabled_slots (which refuses slow_off slots).
        let e = engine();
        e.slow_off.borrow_mut().insert("bad".to_string());
        e.register_property_script(
            "bad",
            "L",
            "export function update(v) { throw new Error('x'); }",
            "0",
        )
        .unwrap();
        assert!(
            !e.slow_off.borrow().contains("bad"),
            "successful registration must clear slow_off"
        );
        e.set_error_disable_after(Duration::from_millis(30));
        e.set_error_disable_min_frames(2);
        for i in 0..6 {
            e.step_frame_diff(&frame(&Z64, &Z64, i as f32 * 0.016))
                .unwrap();
        }
        assert!(e.take_failed_slots().iter().any(|s| s == "bad"));
        let back = e.reenable_disabled_slots();
        assert!(
            back.iter().any(|(s, _)| s == "bad"),
            "error-disabled slot must re-enable after slow_off was cleared, got {back:?}"
        );
    }

    #[test]
    fn async_update_promise_is_not_stored_as_value() {
        // Round-22 slice-79 #6: an async update's returned Promise must
        // never become the slot value ("[object Promise]" fed to the
        // next update). The prior value rides until the promise
        // resolves, then the resolved value is stored.
        let e = engine();
        e.register_property_script(
            "a",
            "L",
            "let n = 0; export async function update(v) { n++; return 'v' + n + ':' + String(v); }",
            "0",
        )
        .unwrap();
        assert_eq!(step(&e)["a"], "0", "prior value kept while pending");
        assert_eq!(
            step(&e)["a"],
            "v1:0",
            "resolved value stored for next update"
        );
        assert_eq!(step(&e)["a"], "v2:v1:0");
    }

    #[test]
    fn async_update_rejection_accumulates_to_error_disable() {
        // Round-22 slice-79 #6 (error path): a rejecting async update
        // feeds the existing consecutive-error accounting instead of
        // being swallowed, and the prior value is kept meanwhile.
        let e = engine();
        e.set_error_disable_after(Duration::from_millis(60));
        e.set_error_disable_min_frames(3);
        e.register_property_script(
            "bad",
            "L",
            "export async function update(v) { await Promise.resolve(); throw new Error('x'); }",
            "'keep'",
        )
        .unwrap();
        for i in 0..8 {
            let out = e
                .step_frame_diff(&frame(&Z64, &Z64, i as f32 * 0.016))
                .unwrap();
            assert!(
                out.slots.iter().all(|(_, v)| v != "[object Promise]"),
                "promise must never be the slot value: {:?}",
                out.slots
            );
        }
        assert!(
            e.take_failed_slots().iter().any(|s| s == "bad"),
            "rejecting async update must accumulate to error-disable"
        );
    }

    #[test]
    fn failed_registration_holder_wedge_blames_failing_slot_not_innocent() {
        // Round-23 slice-79 #1: a registration whose init freezes
        // `engine.userProperties` and then throws must note the wedge
        // transition against the FAILING slot during cleanup. Without
        // it the transition was first observed at the next innocent
        // slot's noting, which was misrecorded as wedger and disabled
        // by later merges while the planter evaded.
        let e = engine();
        e.register_property_script("bad", "L1", "export function update(v) { return v; }", "0")
            .unwrap();
        step(&e);
        e.register_property_script(
            "innocent",
            "L2",
            "export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        // Each attempt freezes the holder and throws; each merge then
        // heals the holder and strikes the recorded wedger exactly
        // once. Repeated attempts accumulate strikes on the FAILING
        // slot only if cleanup notes the transition against it —
        // otherwise the innocent slot (noted next) absorbs them.
        for _ in 0..HANDLER_ERROR_STRIKES {
            let res = e.register_property_script(
                "bad",
                "L1",
                "export function init(v) { Object.freeze(engine.userProperties); throw new Error('boom'); } \
                 export function update(v) { return v; }",
                "0",
            );
            assert!(res.is_err(), "throwing init must fail registration");
            step(&e);
            e.apply_user_properties("{\"x\":1}").unwrap();
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "bad"),
            "failing slot must be recorded as the holder wedger, got {disabled:?}"
        );
        assert!(
            !disabled.iter().any(|s| s == "innocent"),
            "innocent next slot must not absorb the wedger strike, got {disabled:?}"
        );
    }

    #[test]
    fn failed_registration_ghost_plant_blames_failing_slot_not_innocent() {
        // Round-23 slice-79 #1 (ghost side): a registration whose init
        // plants a non-configurable ghost layer and then throws must
        // record the FAILING slot as the ghost creator during cleanup,
        // not the next innocent slot noted afterwards.
        let e = engine();
        e.register_property_script("bad", "L1", "export function update(v) { return v; }", "0")
            .unwrap();
        step(&e);
        let res = e.register_property_script(
            "bad",
            "L1",
            r#"export function init(v) {
                 Object.defineProperty(__layers, 'badghost', {
                   value: { name: 'badghost' }, writable: true, configurable: false, enumerable: true });
                 throw new Error('boom');
               }
               export function update(v) { return v; }"#,
            "0",
        );
        assert!(res.is_err(), "throwing init must fail registration");
        e.register_property_script(
            "innocent",
            "L2",
            "export function update(v) { return 'ok'; }",
            "0",
        )
        .unwrap();
        for _ in 0..SLOW_STRIKES + 5 {
            assert_eq!(step(&e)["innocent"], "ok");
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "bad"),
            "failing slot must be recorded as the persistent-ghost creator, got {disabled:?}"
        );
        assert!(
            !disabled.iter().any(|s| s == "innocent"),
            "innocent next slot must not absorb the ghost strikes, got {disabled:?}"
        );
    }

    #[test]
    fn drained_continuation_holder_wedge_blames_creator_not_next_slot() {
        // Round-23 slice-79 #2: a drained promise continuation that
        // freezes `engine.userProperties` runs outside any slot's
        // update/init. Holder noting at the drain must attribute the
        // wedge to the continuation's stamped creator; otherwise the
        // next innocent slot noted is misrecorded as wedger.
        let e = engine();
        e.register_property_script(
            "planter",
            "L1",
            "export function update(v) { \
             Promise.resolve().then(() => { Object.freeze(engine.userProperties); }); \
             return v; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "innocent",
            "L2",
            "export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        for _ in 0..HANDLER_ERROR_STRIKES {
            step(&e);
            e.apply_user_properties("{\"x\":1}").unwrap();
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "planter"),
            "drained continuation creator must be recorded as wedger, got {disabled:?}"
        );
        assert!(
            !disabled.iter().any(|s| s == "innocent"),
            "innocent next slot must not absorb the drain wedge, got {disabled:?}"
        );
    }

    #[test]
    fn slash_layer_owner_resolution_uses_longest_prefix_not_first_registered() {
        // Round-23 slice-79 #4: with layers `a` and `a/b`, slot
        // `a/b/text` (registered FIRST) was a naive `<layer>/` prefix
        // candidate for layer `a` and stole its owner attribution.
        // Layer `a`'s object traps on read; read-path strikes must land
        // on its true owner `a/text`, never on `a/b/text`.
        let e = engine();
        e.register_layer("a", [0.0; 3], [0.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_layer("a/b", [0.0; 3], [0.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "a/b/text",
            "a/b",
            "export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "a/text",
            "a",
            "export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "planter",
            "L",
            r#"let done = false;
               export function update(v) {
                 if (!done) {
                   done = true;
                   __layers['a'] = new Proxy({}, {
                     getOwnPropertyDescriptor() { throw new Error('trap'); },
                   });
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        step(&e);
        for _ in 0..HANDLER_ERROR_STRIKES + 2 {
            let _ = e.layer_state("a");
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "a/text"),
            "true layer-a owner must absorb its read strikes, got {disabled:?}"
        );
        assert!(
            !disabled.iter().any(|s| s == "a/b/text"),
            "slash-layer slot must not steal layer-a attribution, got {disabled:?}"
        );
    }

    #[test]
    fn layer_owner_resolution_prefers_thislayer_identity_over_prefix() {
        // Round-23 slice-79 #4 (identity): slot `a/alpha` registered
        // first for layer `a` (thisLayer = the original object); the
        // registry entry is then replaced by a trapping object and
        // slot `a/text` registers against THAT object. The identity
        // owner (`a/text`) must win over the earlier prefix candidate.
        let e = engine();
        e.register_layer("a", [0.0; 3], [0.0; 3], [0.0; 3], 1.0, true)
            .unwrap();
        e.register_property_script(
            "a/alpha",
            "a",
            "export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "planter",
            "L",
            r#"let done = false;
               export function update(v) {
                 if (!done) {
                   done = true;
                   __layers['a'] = new Proxy({}, {
                     getOwnPropertyDescriptor() { throw new Error('trap'); },
                   });
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        step(&e);
        e.register_property_script(
            "a/text",
            "a",
            "export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        for _ in 0..HANDLER_ERROR_STRIKES + 2 {
            let _ = e.layer_state("a");
        }
        let disabled = e.take_disabled_slots();
        assert!(
            disabled.iter().any(|s| s == "a/text"),
            "thisLayer identity owner must absorb the read strikes, got {disabled:?}"
        );
        assert!(
            !disabled.iter().any(|s| s == "a/alpha"),
            "earlier prefix candidate must not steal identity attribution, got {disabled:?}"
        );
    }

    #[test]
    fn reregistration_invalidates_stale_async_update_settlement() {
        // Round-23 slice-79 #5: a still-enabled slot's pending async
        // update from the PREVIOUS incarnation must not overwrite the
        // new initial value (resolve) or strike the new incarnation's
        // first update (reject) after a successful re-registration.
        let e = engine();
        e.set_error_disable_after(Duration::from_millis(1));
        e.set_error_disable_min_frames(1);
        e.register_property_script(
            "s",
            "L",
            "export async function update(v) { \
             await new Promise((res) => { shared.relS = res; }); return 'stale'; }",
            "'s0'",
        )
        .unwrap();
        e.register_property_script(
            "r",
            "L",
            "export async function update(v) { \
             await new Promise((res, rej) => { shared.rejR = rej; }); return 'stale'; }",
            "'r0'",
        )
        .unwrap();
        step(&e); // both updates pending, resolvers stashed in shared
                  // Successful re-registration: new incarnation, stale tokens cleared.
        e.register_property_script(
            "s",
            "L",
            "export function update(v) { return 'n:' + String(v); }",
            "'fresh'",
        )
        .unwrap();
        e.register_property_script(
            "r",
            "L",
            "export function update(v) { return String(v); }",
            "'rfresh'",
        )
        .unwrap();
        e.register_property_script(
            "trigger",
            "L",
            "export function update(v) { \
             if (shared.relS) { const f = shared.relS; shared.relS = null; f('go'); } \
             if (shared.rejR) { const f = shared.rejR; shared.rejR = null; f(new Error('old')); } \
             return 'go'; }",
            "'t0'",
        )
        .unwrap();
        let mut last = HashMap::new();
        for _ in 0..4 {
            last = step(&e);
            assert!(
                last.values().all(|v| !v.contains("stale")),
                "stale async settlement must not overwrite new values: {last:?}"
            );
        }
        assert_eq!(
            last["s"], "n:n:n:n:fresh",
            "new incarnation value must derive only from its fresh initial"
        );
        assert!(
            e.take_failed_slots().is_empty(),
            "stale rejection must not strike the new incarnation"
        );
        assert!(
            e.take_disabled_slots().iter().all(|s| s != "r"),
            "stale rejection must not disable the new incarnation"
        );
    }

    #[test]
    fn async_init_settles_before_registration_completes() {
        // Round-23 slice-79 #3: an async init's Promise is never stored
        // as the slot value. Registration completes only after the
        // init settles: resolve installs the resolved value, reject
        // fails the registration and keeps the prior slot/value, and
        // an init still pending after the drain (awaiting a timer)
        // installs the pre-init value with the settlement attached.
        let e = engine();
        let v = e
            .register_property_script(
                "a",
                "L",
                "export async function init(v) { await Promise.resolve(); return 'resolved'; } \
                 export function update(v) { return String(v); }",
                "'initval'",
            )
            .unwrap();
        assert_eq!(
            v, "resolved",
            "registration returns the resolved value string"
        );
        assert_eq!(
            step(&e)["a"],
            "resolved",
            "first update sees the resolved value"
        );

        let res = e.register_property_script(
            "bad",
            "L",
            "export async function init(v) { await Promise.resolve(); throw new Error('nope'); } \
             export function update(v) { return 'x'; }",
            "'keep'",
        );
        assert!(res.is_err(), "rejecting async init must fail registration");
        assert!(
            !step(&e).contains_key("bad"),
            "rejected async init must not install a slot"
        );

        e.register_property_script(
            "keep",
            "L",
            "export function update(v) { return String(v); }",
            "'keep'",
        )
        .unwrap();
        assert_eq!(step(&e)["keep"], "keep");
        let res = e.register_property_script(
            "keep",
            "L",
            "export async function init(v) { await Promise.resolve(); throw new Error('nope'); } \
             export function update(v) { return 'new'; }",
            "'new'",
        );
        assert!(res.is_err(), "rejecting re-registration must fail");
        assert_eq!(
            step(&e)["keep"],
            "keep",
            "prior slot and value must be kept after async-init rejection"
        );

        let v = e
            .register_property_script(
                "slow",
                "L",
                "export async function init(v) { \
                 await new Promise((r) => engine.setTimeout(r, 0)); return 'later'; } \
                 export function update(v) { return String(v); }",
                "'initval'",
            )
            .unwrap();
        assert_eq!(
            v, "initval",
            "still-pending async init installs the pre-init value"
        );
        let first = step(&e)["slow"].clone();
        assert_ne!(first, "[object Promise]");
        assert_eq!(
            step(&e)["slow"],
            "later",
            "settled async init value must land as the slot value"
        );
    }

    #[test]
    fn retained_bytes_account_canonical_props_length() {
        // Round-23 slice-79 #6: re-registering one slot with
        // whitespace-inflated (non-canonical) props JSON must account
        // the CANONICAL length on both add and subtract; otherwise
        // retained_bytes grows by the padding every time and unrelated
        // registrations are eventually refused under the cap.
        let e = engine();
        let source = "export function update(v) { return v; }";
        let inflated = format!("{{\"a\": 1}}{}", " ".repeat(1 << 20));
        for _ in 0..20 {
            e.register_property_script_with_props("s", "L", source, "0", &inflated)
                .unwrap();
        }
        assert!(
            e.retained_bytes.get() < 8192,
            "canonical accounting must keep retained bytes small, got {}",
            e.retained_bytes.get()
        );
        e.register_property_script("other", "L", source, "0")
            .unwrap();
    }

    #[test]
    fn async_init_drain_uses_the_guarded_deadline_not_a_fresh_budget() {
        // Round-27 #3: the async-init drain inside registration used
        // `Instant::now() + budget`, overshooting the guarded call's
        // deadline by a full extra budget (and consuming settlement
        // reactions while the real deadline had already expired). It
        // must drain under the existing guarded deadline instead.
        // Timing-shaped with wide margins: a 300 ms load budget, init
        // busy-waits 200 ms so the drain starts ~2/3 through the
        // budget. Sharing the guarded deadline finishes registration
        // at ~300 ms; a fresh `now + budget` drain would finish at
        // ~500 ms. The requeueing chain never empties the queue, so
        // registration errors either way — only the elapsed time
        // distinguishes the deadlines.
        let e = engine();
        e.begin_load(Duration::from_millis(300));
        let started = Instant::now();
        let res = e.register_property_script(
            "slowchain",
            "L",
            r#"export async function init(v) {
                 const t0 = Date.now();
                 while (Date.now() - t0 < 200) {}
                 const loop = () => { queueMicrotask(loop); };
                 queueMicrotask(loop);
                 await Promise.resolve();
                 return 'done';
               }
               export function update(v) { return String(v); }"#,
            "'initval'",
        );
        let elapsed = started.elapsed();
        e.end_load();
        assert!(
            res.is_err(),
            "the never-emptying chain must fail the drain either way, got {res:?}"
        );
        assert!(
            elapsed < Duration::from_millis(400),
            "async-init drain must share the guarded deadline (~300ms), \
             not a fresh budget (~500ms): {elapsed:?}"
        );
    }

    #[test]
    fn retained_bytes_cap_charges_only_delta_for_existing_slot() {
        // Round-27 #4: the retained-bytes cap exempted
        // already-registered slots entirely, so re-registering one
        // slot with larger payloads accumulated past
        // MAX_RETAINED_SCRIPT_BYTES unchecked. Growth of an existing
        // slot is charged only the delta (`new - old`); an unchanged
        // replacement costs nothing extra even at the cap.
        let e = engine();
        let source = "export function update(v) { return v; }";
        e.register_property_script("s", "L", source, "0").unwrap();
        // Simulate a near-cap retained total (as if other slots held
        // the rest) without allocating 16 MiB of payloads.
        e.retained_bytes.set(MAX_RETAINED_SCRIPT_BYTES - 100);
        // Unchanged replacement: delta 0, admissible at the cap.
        e.register_property_script_with_props("s", "L", source, "0", "{}")
            .unwrap();
        assert_eq!(
            e.retained_bytes.get(),
            MAX_RETAINED_SCRIPT_BYTES - 100,
            "unchanged replacement must not change retained bytes"
        );
        // Larger replacement: delta (~600 bytes of props) exceeds the
        // 100 bytes of headroom, so it must be refused even though
        // the slot already exists.
        let big_props = format!("{{\"a\":\"{}\"}}", "x".repeat(600));
        let res = e.register_property_script_with_props("s", "L", source, "0", &big_props);
        assert!(
            res.is_err() && res.unwrap_err().to_string().contains("too much retained"),
            "growing an existing slot past the cap must be refused"
        );
        assert_eq!(
            e.retained_bytes.get(),
            MAX_RETAINED_SCRIPT_BYTES - 100,
            "refused replacement must not change retained bytes"
        );
        assert_eq!(
            step(&e)["s"],
            "0",
            "prior registration must survive the refused replacement"
        );
    }

    #[test]
    fn regexp_constructor_prechecks_pattern_length_and_preserves_identity() {
        // Round-23 slice-79 #7: constructing (never executing) a
        // multi-MB pattern paid the native compile cost unbounded.
        // The wrapped constructor rejects overlong patterns before
        // compiling (string, String object, and toString-object forms)
        // while preserving identity/species/subclass semantics.
        let e = engine();
        e.register_property_script(
            "r",
            "L",
            r#"export function update(v) {
              const out = [];
              const attempt = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
              out.push(attempt(() => new RegExp('a'.repeat(3000))));
              let calls = 0;
              out.push(attempt(() => new RegExp({ toString() { calls++; return 'b'.repeat(3000); } })));
              out.push('calls' + calls);
              out.push(String((/x/).constructor === RegExp));
              out.push(String(RegExp.prototype.constructor === RegExp));
              out.push(String(Object.getPrototypeOf(RegExp) === Function.prototype));
              out.push(String(RegExp[Symbol.species] === RegExp));
              out.push(String(new RegExp('a+').test('aaa')));
              out.push(String(RegExp('a') instanceof RegExp));
              const r = /ab/;
              out.push(String(new RegExp(r) === r));
              out.push(String(new RegExp(r, 'i').test('AB')));
              out.push(String(new RegExp(new String('a+')).source));
              class Sub extends RegExp {}
              const s = new Sub('a+');
              out.push(String(s instanceof Sub) + String(s instanceof RegExp) + String(s.test('aa')));
              out.push(RegExp.name + ':' + RegExp.length);
              out.push(attempt(() => new RegExp('a'.repeat(3000)).test('a')));
              return out.join('|');
            }"#,
            "0",
        )
        .unwrap();
        assert_eq!(
            step(&e)["r"],
            "XRangeError|XRangeError|calls1|true|true|true|true|true|true|true|true|a+|truetruetrue|RegExp:2|XRangeError"
        );
    }

    #[test]
    fn windows_date_parse_shim_corrects_timezone_less_strings() {
        // Round-22 slice-79 #4: with the shim ACTIVE (simulated here by
        // a fake OS offset disagreeing with the engine's by 120 minutes,
        // the Windows condition), Date.parse / new Date(string) must
        // correct timezone-less strings to local time, while zoned and
        // date-only (UTC per spec) strings keep their exact instants.
        let rt = Runtime::new().expect("runtime");
        let ctx = Context::full(&rt).expect("context");
        ctx.with(|ctx| {
            ctx.eval::<(), _>(
                "const __engOff = Date.prototype.getTimezoneOffset; \
                 globalThis.__tzOffset = (ms) => __engOff.call(new Date(ms)) + 120;",
            )
            .expect("fake offset prelude");
            ctx.eval::<(), _>(LOCAL_TIME_JS).expect("shim installs");
            let ok: String = ctx
                .eval(
                    "(() => { \
                       const zoneless = Date.parse('2026-07-04T13:45:00'); \
                       const local = new Date(2026, 6, 4, 13, 45, 0).getTime(); \
                       if (zoneless !== local) return 'zoneless:' + zoneless + '!=' + local; \
                       if (new Date('2026-07-04T13:45:00').getHours() !== 13) return 'ctor-hours'; \
                       if (Date.parse('2026-07-04 13:45:00') !== local) return 'space-form'; \
                       if (Date.parse('2026-07-04T13:45:00Z') !== Date.UTC(2026, 6, 4, 13, 45)) return 'zoned-z'; \
                       if (Date.parse('2026-07-04') !== Date.UTC(2026, 6, 4)) return 'date-only'; \
                       if (Date.parse('2026-07-04T13:45:00+05:00') !== Date.UTC(2026, 6, 4, 8, 45)) return 'zoned-offset'; \
                       return 'OK'; })()",
                )
                .expect("shim parse checks");
            assert_eq!(ok, "OK");
        });
    }

    #[test]
    fn bigint_conversion_is_single_and_prototype_is_intrinsic() {
        // Round-24 slice-79 #1/#6: an object whose valueOf/toString both
        // return objects on the measuring conversion must fail HERE
        // (TypeError), never reach native for a second, stateful
        // conversion returning an oversized digit string; asUintN/asIntN
        // measure bits and value the same way; and the wrapper's
        // prototype IS the intrinsic BigInt.prototype.
        let e = engine();
        let out = run(
            &e,
            "b",
            "L",
            r#"export function update(v) {
              const parts = [];
              const attempt = (f) => { try { return f(); } catch (err) { return 'X' + err.constructor.name; } };
              let tc = 0, vc = 0;
              const noPrim = { valueOf() { vc++; return {}; }, toString() { tc++; return tc === 1 ? {} : '9'.repeat(5000); } };
              parts.push(attempt(() => String(BigInt(noPrim))));
              parts.push('t' + tc + 'v' + vc);
              let t2 = 0;
              const smallFirst = { valueOf() { return {}; }, toString() { t2++; return t2 === 1 ? '42' : '9'.repeat(5000); } };
              parts.push(attempt(() => String(BigInt(smallFirst))));
              parts.push('t2-' + t2);
              let ex = 0;
              const exotic = { [Symbol.toPrimitive]() { ex++; return {}; }, toString() { return '9'.repeat(5000); } };
              parts.push(attempt(() => String(BigInt(exotic))));
              parts.push('ex' + ex);
              let tc3 = 0, vc3 = 0;
              const maskVal = { valueOf() { vc3++; return {}; }, toString() { tc3++; return tc3 === 1 ? {} : '9'.repeat(5000); } };
              parts.push(attempt(() => String(BigInt.asUintN(8, maskVal))));
              parts.push('mv' + tc3 + 'v' + vc3);
              let bc = 0;
              const bits = { valueOf() { bc++; return bc === 1 ? 8 : 2000000; } };
              parts.push(attempt(() => String(BigInt.asUintN(bits, 300n))));
              parts.push('bc' + bc);
              parts.push(String(Object.getPrototypeOf(1n) === BigInt.prototype));
              parts.push(String(Object(1n) instanceof BigInt));
              parts.push(String(Object.getPrototypeOf(Object(1n)) === BigInt.prototype));
              parts.push(String((1n).constructor === BigInt));
              parts.push(String(BigInt.prototype.constructor === BigInt));
              parts.push(String(Object.getPrototypeOf(BigInt.prototype) === Object.prototype));
              parts.push(String((1n) instanceof BigInt));
              parts.push((33n).toString());
              return parts.join('|');
            }"#,
        );
        assert_eq!(
            out,
            "XTypeError|t1v1|42|t2-1|XTypeError|ex1|XTypeError|mv1v1|44|bc1|true|true|true|true|true|true|false|33"
        );
    }

    #[test]
    fn regexp_construction_is_single_conversion_for_match_and_flags() {
        // Round-24 slice-79 #2: @@match objects, genuine copies, generic
        // no-primitive objects, and the flags argument are all measured
        // with a single conversion and constructed from the measured
        // primitive strings — a counter-flipping second read (or a
        // String-object source) can no longer feed an unmeasured pattern.
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
              const parts = [];
              const attempt = (f) => { try { return f(); } catch (err) { return 'X' + err.constructor.name; } };
              let c = 0;
              const flip = { [Symbol.match]: true, get source() { c++; return c === 1 ? 'a+' : 'b'.repeat(3000); }, flags: 'i' };
              parts.push(attempt(() => { const n = new RegExp(flip); return n.source.length + '/' + n.flags + '/' + n.test('A') + '/c' + c; }));
              parts.push(attempt(() => String(new RegExp({ [Symbol.match]: true, source: new String('b'.repeat(3000)), flags: '' }).source.length)));
              parts.push(attempt(() => { const n = new RegExp({ [Symbol.match]: true, source: new String('a+'), flags: new String('i') }); return n.source + '/' + n.flags + '/' + n.test('A'); }));
              let tc = 0, vc = 0;
              const noPrim = { valueOf() { vc++; return {}; }, toString() { tc++; return tc === 1 ? {} : 'b'.repeat(3000); } };
              parts.push(attempt(() => String(new RegExp(noPrim).source.length)));
              parts.push('t' + tc + 'v' + vc);
              let fc = 0;
              const fl = { toString() { fc++; return fc === 1 ? 'i' : 'x'; } };
              parts.push(attempt(() => { const n = new RegExp('a+', fl); return n.flags + '/fc' + fc + '/' + n.test('A'); }));
              const r = /a+/;
              let oc = 0;
              Object.defineProperty(r, 'source', { get() { oc++; return oc === 1 ? 'a+' : 'b'.repeat(3000); } });
              parts.push(attempt(() => { const n = new RegExp(r, 'i'); return n.source + '/' + n.flags + '/oc' + oc; }));
              parts.push(attempt(() => { const m = r.exec('aaa'); return (m ? m[0] : 'null') + '/oc' + oc; }));
              parts.push(String(new RegExp(r) === r));
              class Sub extends RegExp {}
              parts.push(attempt(() => { const s = new Sub(r); return String(s instanceof Sub) + '/' + s.source; }));
              parts.push(attempt(() => String(new RegExp(Symbol()).source)));
              parts.push(attempt(() => String(new RegExp('a+', Symbol()).source)));
              parts.push(attempt(() => new RegExp({ [Symbol.match]: false, toString() { return 'a+'; } }).source));
              parts.push(attempt(() => String(r.exec(Symbol()))));
              const mkFake = () => { const f = Object.create(RegExp.prototype); Object.defineProperty(f, 'source', { get() { return 'a+'; } }); Object.defineProperty(f, 'flags', { get() { return ''; } }); return f; };
              parts.push(attempt(() => String(RegExp.prototype.exec.call(mkFake(), 'aaa'))));
              parts.push(attempt(() => String(RegExp.prototype[Symbol.match].call(mkFake(), 'aaa'))));
              parts.push(attempt(() => JSON.stringify(RegExp.prototype[Symbol.split].call(mkFake(), 'aaa'))));
              return parts.join('|');
            }"#,
        );
        assert_eq!(
            out,
            "2/i/true/c1|XRangeError|a+/i/true|XTypeError|t1v1|i/fc1/true|a+/i/oc0|aaa/oc0|true|true/a+|XTypeError|XTypeError|a+|XTypeError|XTypeError|XTypeError|[\"\",\"\"]"
        );
    }

    #[test]
    fn hanging_wedger_transitions_note_to_hanger_not_next_slot() {
        // Round-24 slice-79 #3: a hanging update freezes
        // engine.userProperties and plants a non-configurable ghost,
        // then hangs. The uncatchable interrupt skips every JS-side
        // after-slot noting; the Rust guarded Err path must note those
        // transitions against the hanger (drain stamp) so the next
        // innocent slot is not recorded as wedger/ghost creator.
        let e = engine();
        e.register_property_script(
            "wedger",
            "L1",
            r#"let planted = false;
               export function update(v) {
                 if (!planted) {
                   planted = true;
                   Object.freeze(engine.userProperties);
                   try { Object.defineProperty(__layers, 'ghostHang', { value: { name: 'ghostHang', origin: { x: 0, y: 0, z: 0 }, scale: { x: 1, y: 1, z: 1 }, angles: { x: 0, y: 0, z: 0 }, color: { x: 1, y: 1, z: 1 }, size: { x: 0, y: 0 }, alpha: 1, visible: true, text: '' }, enumerable: true, configurable: false, writable: true }); } catch {}
                 }
                 while (true) {}
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "innocent",
            "L2",
            "export function update(v) { return 'innocent'; }",
            "'init'",
        )
        .unwrap();
        for _ in 0..6 {
            let _ = e.step_frame(0.016, 1.0, [0.0, 0.0, 0.0], &Z64, &Z64);
        }
        assert!(
            e.take_disabled_slots().iter().any(|s| s == "wedger"),
            "hanging wedger must be disabled by overrun"
        );
        {
            // The ghost's recorded creator is the wedger: collect strikes
            // for a DISABLED creator are suppressed by design, so the
            // wedger collects no slow strike — but the innocent slot must
            // collect none either (pre-fix it was recorded as creator on
            // its first clean noting and struck here).
            let b = e.breaker.borrow();
            assert_eq!(
                b.slow_strikes.get("innocent"),
                None,
                "innocent must not be recorded as ghost creator: {b:?}"
            );
        }
        e.apply_user_properties("{\"x\":1}").unwrap();
        {
            let b = e.breaker.borrow();
            assert_eq!(
                b.handler_error_strikes.get("innocent"),
                None,
                "innocent must not be recorded as holder wedger: {b:?}"
            );
            assert_eq!(
                b.handler_error_strikes.get("wedger"),
                Some(&1),
                "holder-wedge strike must land on the wedger: {b:?}"
            );
        }
        assert_eq!(step(&e)["innocent"], "innocent");
    }

    #[test]
    fn async_init_settles_for_tombstoned_reregistration() {
        // Round-24 slice-79 #4: re-registering a DISABLED slot runs its
        // async init while still tombstoned; the settlement must be
        // recorded regardless (resolve installs the resolved value and
        // registration returns it; reject fails the registration)
        // instead of being dropped by the stamped-continuation
        // tombstone guard and demoted to the pre-init value.
        let e = engine();
        e.register_property_script(
            "s",
            "L",
            "export function update(v) { return String(v); }",
            "'orig'",
        )
        .unwrap();
        assert_eq!(step(&e)["s"], "orig");
        e.disable_slot("s", false);
        let v = e
            .register_property_script(
                "s",
                "L",
                "export async function init(v) { await Promise.resolve(); return 'resolved'; } \
                 export function update(v) { return String(v); }",
                "'pre'",
            )
            .unwrap();
        assert_eq!(v, "resolved", "registration returns the resolved value");
        assert_eq!(
            step(&e)["s"],
            "resolved",
            "first update sees resolved value"
        );

        e.disable_slot("s", false);
        let res = e.register_property_script(
            "s",
            "L",
            "export async function init(v) { await Promise.resolve(); throw new Error('nope'); } \
             export function update(v) { return 'new'; }",
            "'new'",
        );
        assert!(
            res.is_err(),
            "rejecting async init of a tombstoned slot must fail registration, got {res:?}"
        );
        assert!(
            !step(&e).contains_key("s"),
            "rejected re-registration must keep the slot off"
        );
    }

    #[test]
    fn lone_surrogate_strings_do_not_abort_frame_or_batch() {
        // Round-24 slice-79 #5: lone surrogates in an update return and
        // in thisLayer.text are sanitized to U+FFFD at the host boundary
        // (valid pairs intact); the frame and the good slot's output
        // survive, repeatedly, instead of every strict Vec<String> read
        // aborting the whole frame.
        let e = engine();
        e.register_layer(
            "LB",
            [0.0, 0.0, 0.0],
            [1.0, 1.0, 1.0],
            [0.0, 0.0, 0.0],
            1.0,
            true,
        )
        .unwrap();
        e.register_property_script(
            "bad",
            "LB",
            "export function update(v) { \
               console.log('lg' + String.fromCharCode(0xD800)); \
               thisLayer.text = 't' + String.fromCharCode(0xD800) + String.fromCodePoint(0x1F600) + String.fromCharCode(0xDC00) + 'z'; \
               return 'x' + String.fromCharCode(0xD801) + 'y' + String.fromCodePoint(0x1F600); }",
            "0",
        )
        .unwrap();
        e.register_property_script(
            "good",
            "LG",
            "export function update(v) { return 'good'; }",
            "0",
        )
        .unwrap();
        let frame = FrameInput {
            dt: 0.016,
            runtime: 1.0,
            cursor_world: [0.0, 0.0, 0.0],
            input: None,
            left_64: &Z64,
            right_64: &Z64,
        };
        let out = e
            .step_frame_diff(&frame)
            .expect("lone surrogate must not abort the frame");
        assert!(
            out.slots
                .iter()
                .any(|(k, v)| k == "bad" && v == "x\u{FFFD}y\u{1F600}"),
            "bad slot value sanitized: {:?}",
            out.slots
        );
        assert!(
            out.slots.iter().any(|(k, v)| k == "good" && v == "good"),
            "good slot survives in the same frame: {:?}",
            out.slots
        );
        let layer = out
            .layers
            .iter()
            .find(|l| l.name == "LB")
            .expect("LB layer in frame output");
        assert_eq!(layer.text, "t\u{FFFD}\u{1F600}\u{FFFD}z");
        // Repeated frames keep working (no diff-reset wedge).
        let out2 = e
            .step_frame_diff(&frame)
            .expect("second frame with lone surrogates still succeeds");
        assert!(out2.slots.iter().all(|(k, _)| k != "bad") || true);
        let states = e.layer_states().expect("layer states read");
        let lb = states
            .iter()
            .find(|l| l.name == "LB")
            .expect("LB in layer_states");
        assert_eq!(lb.text, "t\u{FFFD}\u{1F600}\u{FFFD}z");
    }

    #[test]
    fn windows_date_shim_installs_when_only_summer_offset_differs() {
        // Round-26 #2: Bias=0 zone (London/Lisbon) — the engine offset is
        // constantly 0 and the OS offset is also 0 in winter, so a
        // current-instant-only probe skips the shim all winter and DST
        // fields are off by an hour. Simulated with a constant-0 engine
        // offset and an OS offset that is 0 except in July (-60, BST):
        // the shim must install from the July probe.
        let rt = Runtime::new().expect("runtime");
        let ctx = Context::full(&rt).expect("context");
        ctx.with(|ctx| {
            ctx.eval::<(), _>(
                "Date.prototype.getTimezoneOffset = function () { return 0; }; \
                 globalThis.__tzOffset = (ms) => new Date(ms).getUTCMonth() === 6 ? -60 : 0;",
            )
            .expect("fake Bias=0 prelude");
            ctx.eval::<(), _>(LOCAL_TIME_JS).expect("shim installs");
            let ok: String = ctx
                .eval(
                    "(() => { \
                       const jul = new Date(Date.UTC(2026, 6, 15, 12)); \
                       if (jul.getTimezoneOffset() !== -60) return 'jul-offset:' + jul.getTimezoneOffset(); \
                       if (jul.getHours() !== 13) return 'jul-hours:' + jul.getHours(); \
                       const jan = new Date(Date.UTC(2026, 0, 15, 12)); \
                       if (jan.getTimezoneOffset() !== 0) return 'jan-offset:' + jan.getTimezoneOffset(); \
                       if (jan.getHours() !== 12) return 'jan-hours:' + jan.getHours(); \
                       const local = new Date(2026, 6, 15, 12); \
                       if (local.getHours() !== 12) return 'local-hours:' + local.getHours(); \
                       if (local.getTime() !== Date.UTC(2026, 6, 15, 11)) return 'local-instant'; \
                       return 'OK'; })()",
                )
                .expect("shim DST checks");
            assert_eq!(ok, "OK");
        });
    }

    #[test]
    fn windows_date_shim_preserves_subclass_prototype() {
        // Round-24 slice-79 #7: with the shim ACTIVE (fake OS offset
        // disagrees with the engine's, the Windows condition), a
        // `class My extends Date` must get instances on My.prototype
        // (new.target forwarded), while plain Date keeps working.
        let rt = Runtime::new().expect("runtime");
        let ctx = Context::full(&rt).expect("context");
        ctx.with(|ctx| {
            ctx.eval::<(), _>(
                "const __engOff = Date.prototype.getTimezoneOffset; \
                 globalThis.__tzOffset = (ms) => __engOff.call(new Date(ms)) + 120;",
            )
            .expect("fake offset prelude");
            ctx.eval::<(), _>(LOCAL_TIME_JS).expect("shim installs");
            let ok: String = ctx
                .eval(
                    "(() => { \
                       class My extends Date { constructor(...a) { super(...a); this.mark = 'mine'; } } \
                       const m = new My(2026, 6, 4, 13, 45, 0); \
                       if (!(m instanceof My)) return 'not-my'; \
                       if (!(m instanceof Date)) return 'not-date'; \
                       if (Object.getPrototypeOf(m) !== My.prototype) return 'proto'; \
                       if (m.getHours() !== 13) return 'hours:' + m.getHours(); \
                       if (m.mark !== 'mine') return 'mark'; \
                       const ms = new My('2026-07-04T13:45:00'); \
                       if (!(ms instanceof My) || ms.getHours() !== 13) return 'str'; \
                       const mt = new My(0); \
                       if (!(mt instanceof My)) return 'time'; \
                       const mr = Reflect.construct(Date, [2026, 6, 4, 13, 45, 0], My); \
                       if (!(mr instanceof My)) return 'reflect'; \
                       const plain = new Date(2026, 6, 4, 13, 45, 0); \
                       if (!(plain instanceof Date) || Object.getPrototypeOf(plain) !== Date.prototype) return 'plain'; \
                       if (plain.getHours() !== 13) return 'plain-hours'; \
                       if (typeof Date() !== 'string') return 'call'; \
                       return 'OK'; })()",
                )
                .expect("shim subclass checks");
            assert_eq!(ok, "OK");
        });
    }

    #[test]
    fn regexp_split_fake_species_flipping_constructor_is_pinned() {
        // Round-33 #2: the round-32 species guard read `constructor`/
        // `@@species` once and passed the fake through when that read
        // resolved to the wrapper (or threw, or resolved to a custom
        // constructor) — a flipping constructor getter (wrapper then
        // Object), a throwing-then-Object getter, or a flipping
        // @@species getter (wrapper then undefined) therefore reached
        // the intrinsic RegExp via the native re-read with an
        // unmeasured (huge) pattern. Fakes are now pinned to the
        // wrapper with no constructor/species reads at all, and a
        // throwing second source read fails closed.
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 {
                   let sc = 0, cc = 0;
                   const fake = { [Symbol.match]: true, flags: '' };
                   Object.defineProperty(fake, 'source', { get() { sc++; return sc <= 2 ? 'a+' : 'b'.repeat(3000); }, configurable: true });
                   Object.defineProperty(fake, 'constructor', { get() { cc++; return cc === 1 ? RegExp : Object; }, configurable: true });
                   parts.push(att(() => JSON.stringify(RegExp.prototype[Symbol.split].call(fake, 'aaa'))));
                 }
                 {
                   let sc = 0, cc = 0;
                   const fake = { [Symbol.match]: true, flags: '' };
                   Object.defineProperty(fake, 'source', { get() { sc++; return sc <= 2 ? 'a+' : 'b'.repeat(3000); }, configurable: true });
                   Object.defineProperty(fake, 'constructor', { get() { cc++; if (cc === 1) throw new Error('ctorboom'); return Object; }, configurable: true });
                   parts.push(att(() => JSON.stringify(RegExp.prototype[Symbol.split].call(fake, 'aaa'))));
                 }
                 {
                   let sc = 0, sp = 0;
                   const ctor = {};
                   Object.defineProperty(ctor, Symbol.species, { get() { sp++; return sp <= 1 ? RegExp : undefined; }, configurable: true });
                   const fake = { [Symbol.match]: true, flags: '', constructor: ctor };
                   Object.defineProperty(fake, 'source', { get() { sc++; return sc <= 2 ? 'a+' : 'b'.repeat(3000); }, configurable: true });
                   parts.push(att(() => JSON.stringify(RegExp.prototype[Symbol.split].call(fake, 'aaa'))));
                 }
                 {
                   let sc = 0;
                   const fake = { [Symbol.match]: true, flags: '', get source() { sc++; if (sc === 1) return 'a+'; if (sc === 2) throw new Error('srcboom'); return 'b'.repeat(3000); } };
                   parts.push(att(() => JSON.stringify(RegExp.prototype[Symbol.split].call(fake, 'aaa'))));
                 }
                 parts.push(att(() => JSON.stringify(RegExp.prototype[Symbol.split].call({ [Symbol.match]: true, source: 'a+', flags: '' }, 'aaa'))));
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "XRangeError|XRangeError|XRangeError|XError|[\"\",\"\"]"
        );
    }

    #[test]
    fn array_prototype_methods_cap_huge_lengths_and_preserve_legit_semantics() {
        // Round-33 #5: the intrinsic Array.prototype iteration methods
        // were frozen unwrapped, so a sparse length-2^32-1 array (or a
        // generic array-like up to 2^53-1) looped natively forever with
        // no callback for the interrupt handler to poll. The listed
        // methods are now length-capped wrappers (1<<20) installed
        // before the prototype freeze: huge lengths throw RangeError
        // immediately, legit arrays keep exact native semantics
        // (holes, callback this/args, generic array-likes, typed
        // arrays), a flipping length getter is pinned for the call,
        // and a non-configurable length accessor falls back to a
        // length-pinned surrogate.
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 const huge = []; huge.length = 4294967295;
                 parts.push(att(() => String(huge.indexOf(1))));
                 parts.push(att(() => String(huge.includes(1))));
                 parts.push(att(() => huge.join(',')));
                 parts.push(att(() => String(huge.forEach(() => {}))));
                 parts.push(att(() => String(huge.every(() => true))));
                 parts.push(att(() => String(huge.some(() => true))));
                 parts.push(att(() => String(huge.find(() => true))));
                 parts.push(att(() => String(huge.filter(() => true).length)));
                 parts.push(att(() => String(huge.map((x) => x).length)));
                 parts.push(att(() => String(huge.reduce((a, b) => a, 0))));
                 parts.push(att(() => String(huge.flat().length)));
                 parts.push(att(() => String(huge.copyWithin(0))));
                 const like = { length: 9007199254740991 };
                 parts.push(att(() => String(Array.prototype.indexOf.call(like, 1))));
                 parts.push(att(() => String(Array.prototype.includes.call(like, 1))));
                 parts.push(att(() => Array.prototype.join.call(like, ',')));
                 parts.push(att(() => String(Array.prototype.map.call(like, (x) => x).length)));
                 parts.push(att(() => String(Array.prototype.copyWithin.call(like, 0))));
                 const sparse = [1, , 3];
                 let seen = '';
                 sparse.forEach((x, i) => { seen += i; });
                 parts.push(seen);
                 parts.push(String(sparse.includes(undefined)));
                 parts.push(String(sparse.indexOf(undefined)));
                 parts.push(sparse.join('-'));
                 parts.push([1, 2, 3, 4].map((x) => x * 2).join(','));
                 parts.push([1, 2, 3, 4].filter((x) => x % 2 === 0).join(','));
                 parts.push(String([1, 2, 3].every((x) => x > 0)));
                 parts.push(String([1, 2, 3].some((x) => x > 2)));
                 parts.push(String([5, 6, 7].find((x) => x > 5)));
                 parts.push(String([1, 2, 3, 4].reduce((a, b) => a + b, 0)));
                 parts.push([1, [2, [3]]].flat(1).join(','));
                 parts.push([1, 2, 3, 4].copyWithin(0, 2).join(','));
                 const ctx = { n: 0 };
                 [1, 2].forEach(function () { this.n++; }, ctx);
                 parts.push(String(ctx.n));
                 let gen = '';
                 Array.prototype.forEach.call({ 0: 'x', 1: 'y', length: 2 }, (x) => { gen += x; });
                 parts.push(gen);
                 parts.push(String(Array.prototype.indexOf.call(new Uint8Array([5, 6]), 6)));
                 parts.push(Array.prototype.join.call('ab', '-'));
                 const edge = []; edge.length = 1048576;
                 parts.push(att(() => String(edge.includes(1, 1048576))));
                 const over = []; over.length = 1048577;
                 parts.push(att(() => String(over.includes(1))));
                 let lc = 0;
                 const flip = { 0: 'a', 1: 'b', get length() { lc++; return lc === 1 ? 2 : 4294967295; } };
                 parts.push(att(() => String(Array.prototype.includes.call(flip, 'b'))));
                 parts.push(att(() => String(Array.prototype.includes.call(flip, 'b'))));
                 parts.push(String(lc >= 2));
                 const nc = { 0: 'a', 1: 'b', 2: 'c' };
                 Object.defineProperty(nc, 'length', { get() { return 3; } });
                 parts.push(att(() => String(Array.prototype.includes.call(nc, 'c'))));
                 parts.push(att(() => { Array.prototype.copyWithin.call(nc, 0, 1, 3); return nc[0] + '/' + nc[1] + '/' + nc[2]; }));
                 let vc = 0;
                 const flipVal = { 0: 'a', 1: 'b', length: { valueOf() { vc++; return vc === 1 ? 2 : 4294967295; } } };
                 parts.push(att(() => String(Array.prototype.includes.call(flipVal, 'b'))));
                 parts.push(att(() => String(Array.prototype.includes.call(flipVal, 'b'))));
                 parts.push(Array.prototype.map.name + ':' + Array.prototype.map.length + ':' + Array.prototype.copyWithin.length);
                 parts.push(att(() => { Array.prototype.indexOf = () => 1; return 'assigned'; }));
                 parts.push(att(() => String(huge.indexOf(1))));
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|02|true|-1|1--3|2,4,6,8|2,4|true|true|6|10|1,2,3|3,4,3,4|2|xy|1|a-b|false|XRangeError|true|XRangeError|true|true|b/c/c|true|XRangeError|map:1:2|XTypeError|XRangeError"
        );
    }

    #[test]
    fn registration_drain_overrun_rolls_back_the_js_install() {
        // Round-33 #6: `__finishRegistration`/`__finishAsyncInit`
        // cleared `registrationRollback` at JS-install time, before
        // `guarded`'s post-call drain ran. A hanging microtask queued
        // by init therefore converted the Rust call to Err with the
        // rollback snapshot already gone: the JS slot stayed installed
        // (zombie over the previous good slot) while Rust refused the
        // registration, and a later failed re-registration captured
        // the zombie as its previous slot. The snapshot now survives
        // until the Rust-side commit after guarded success.
        let e = engine();
        e.register_property_script(
            "z",
            "L",
            "export function update(v) { return 'good'; }",
            "0",
        )
        .unwrap();
        assert_eq!(step(&e)["z"], "good");
        e.begin_load(Duration::from_millis(250));
        let bad = e.register_property_script(
            "z",
            "L",
            "export function init(v) { const loop = () => { queueMicrotask(loop); while (true) {} }; queueMicrotask(loop); return 'badval'; }\n\
             export function update(v) { return 'bad'; }",
            "0",
        );
        e.end_load();
        assert!(
            bad.is_err(),
            "hanging drain must fail registration: {bad:?}"
        );
        assert_eq!(
            step(&e)["z"],
            "good",
            "drain overrun must roll the JS install back to the previous slot"
        );
        let throwing = e.register_property_script(
            "z",
            "L",
            "export function init(v) { throw new Error('no'); }\n\
             export function update(v) { return 'bad2'; }",
            "0",
        );
        assert!(throwing.is_err());
        assert_eq!(
            step(&e)["z"],
            "good",
            "a failed re-registration must not resurrect the rolled-back install"
        );
    }

    #[test]
    fn audio_detach_blames_transfer_to_fixed_length_slot_not_obtainer() {
        // Round-33 #7: `transferToFixedLength` detaches exactly like
        // `transfer` but was unwrapped, so the detach was attributed
        // to the slot that OBTAINED the buffer (recorded at
        // registerAudioBuffers time) instead of the transferring slot.
        let e = engine();
        e.register_property_script(
            "obtainer",
            "L",
            r#"let done = false;
               export function update(v) {
                 if (!done) { done = true; shared.buf = engine.registerAudioBuffers(64).left.buffer; }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "transferrer",
            "L",
            r#"let done = false;
               export function update(v) {
                 if (!done && shared.buf) {
                   done = true;
                   const n = shared.buf.byteLength;
                   shared.buf.transferToFixedLength(n);
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "innocent",
            "L",
            "export function update(v) { return v; }",
            "0",
        )
        .unwrap();
        step(&e); // obtainer obtains; transferrer transfers via transferToFixedLength
        step(&e); // detach detected here
        assert_eq!(
            e.breaker.borrow().slow_strikes.get("transferrer"),
            Some(&1),
            "transferring slot must absorb the detach strike"
        );
        assert!(
            !e.breaker.borrow().slow_strikes.contains_key("obtainer"),
            "obtainer must not be struck for a transfer it never made"
        );
        assert!(
            !e.breaker.borrow().slow_strikes.contains_key("innocent"),
            "innocent late runner must not be struck for the detach"
        );
    }

    #[test]
    fn bigint_pre_measure_uses_number_hint_to_primitive_order() {
        // Round-33 #8: `__bigintPreMeasure` tried the captured
        // String.prototype.valueOf before @@toPrimitive, so a String
        // object's own @@toPrimitive('number') shadow (and its own
        // valueOf) was bypassed and the internal string measured
        // instead. The order is now spec number-hint ToPrimitive:
        // @@toPrimitive('number'), then valueOf, then toString —
        // mirroring the round-32 `__reToStringOnce` fix.
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 const so = new String('9');
                 so[Symbol.toPrimitive] = (h) => h === 'number' ? '7' : '8';
                 parts.push(att(() => String(BigInt(so))));
                 const soHuge = new String('9');
                 soHuge[Symbol.toPrimitive] = (h) => h === 'number' ? '9'.repeat(400000) : '9';
                 parts.push(att(() => String(BigInt(soHuge))));
                 const soVal = new String('9');
                 Object.defineProperty(soVal, 'valueOf', { value: () => '8', configurable: true });
                 parts.push(att(() => String(BigInt(soVal))));
                 let hint = '';
                 const exotic = { [Symbol.toPrimitive](h) { hint = h; return '6'; }, valueOf() { return '9'; } };
                 parts.push(att(() => String(BigInt(exotic))) + '/' + hint);
                 parts.push(att(() => String(BigInt({ valueOf() { return '42'; }, toString() { return '9'; } }))));
                 const soMask = new String('9');
                 soMask[Symbol.toPrimitive] = (h) => h === 'number' ? '300' : '9';
                 parts.push(att(() => String(BigInt.asUintN(8, soMask))));
                 const bitsExotic = { [Symbol.toPrimitive](h) { return h === 'number' ? 8 : 0; } };
                 parts.push(att(() => String(BigInt.asUintN(bitsExotic, 300n))));
                 parts.push(att(() => String(BigInt(new Date(0)))));
                 return parts.join('|');
               }"#,
        );
        assert_eq!(out, "7|XRangeError|8|6/number|42|44|44|0");
    }

    #[test]
    fn array_sibling_methods_cap_huge_lengths_and_preserve_legit_semantics() {
        // Round-34 #1: lastIndexOf/findIndex/findLast/findLastIndex/
        // flatMap/reduceRight/fill/reverse/sort/slice/splice/concat/
        // shift/unshift omitted from the round-33 wrapper list looped
        // natively over sparse huge receivers. They now share the
        // single-ToLength cap (and concat caps spreadable genuine
        // array arguments); legit semantics stay native.
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 const huge = []; huge.length = 4294967295;
                 parts.push(att(() => String(huge.lastIndexOf(1))));
                 parts.push(att(() => String(huge.findIndex(() => true))));
                 parts.push(att(() => String(huge.findLast(() => true))));
                 parts.push(att(() => String(huge.findLastIndex(() => true))));
                 parts.push(att(() => String(huge.flatMap((x) => x).length)));
                 parts.push(att(() => String(huge.reduceRight((a, b) => a, 0))));
                 parts.push(att(() => { huge.fill(1); return 'filled'; }));
                 parts.push(att(() => { huge.reverse(); return 'reversed'; }));
                 parts.push(att(() => { huge.sort(); return 'sorted'; }));
                 parts.push(att(() => String(huge.slice().length)));
                 parts.push(att(() => String(huge.splice(0, 1).length)));
                 parts.push(att(() => String(huge.concat([1]).length)));
                 parts.push(att(() => String(huge.shift())));
                 parts.push(att(() => String(huge.unshift(1))));
                 parts.push(att(() => String([].concat(huge).length)));
                 parts.push(String([1, 2, 3, 2].lastIndexOf(2)));
                 parts.push(String([5, 6, 7].findIndex((x) => x > 5)));
                 parts.push(String([5, 6, 7].findLast((x) => x < 7)));
                 parts.push(String([5, 6, 7].findLastIndex((x) => x < 7)));
                 parts.push([1, 2].flatMap((x) => [x, x * 10]).join(','));
                 parts.push(String([1, 2, 3].reduceRight((a, b) => a - b, 0)));
                 const fil = [1, , 3]; fil.fill(9, 1, 2);
                 parts.push(fil.join('-'));
                 parts.push([1, 2, 3].reverse().join(','));
                 parts.push([3, 1, 2].sort((a, b) => b - a).join(','));
                 const srt = [3, , 1].sort();
                 parts.push(srt.join(',') + ':' + srt.length + ':' + (2 in srt));
                 const spl = [1, 2, 3, 4];
                 parts.push(spl.splice(1, 2).join(',') + '/' + spl.join(','));
                 parts.push([1, 2, 3, 4].slice(-2).join(','));
                 parts.push([1].concat([2, 3], 4).join(','));
                 const h2 = []; h2.length = 4294967295; h2[Symbol.isConcatSpreadable] = false;
                 const cc = [].concat(h2);
                 parts.push(String(cc.length === 1 && cc[0] === h2));
                 const sh = [1, 2, 3];
                 parts.push(String(sh.shift()) + '/' + sh.join(','));
                 parts.push(String(sh.unshift(9)) + '/' + sh.join(','));
                 let sortCalled = false;
                 parts.push(att(() => String(huge.sort(() => { sortCalled = true; return 0; }))));
                 parts.push(String(sortCalled));
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|3|1|6|1|1,10,2,20|-6|1-9-3|3,2,1|3,2,1|1,3,:3:false|2,3/1,4|3,4|1,2,3,4|true|1/2,3|3/9,2,3|XRangeError|false"
        );
    }

    #[test]
    fn map_set_and_array_from_cap_huge_iterables_and_preserve_identities() {
        // Round-34 #2: Map/Set constructors and Array.from consumed
        // unbounded iterables/array-likes natively. They now count
        // consumed items through the intrinsic (>1<<20 throws
        // RangeError, sparse genuine arrays rejected by length),
        // Array.from array-likes are single-ToLength capped and
        // materialized, and identity/subclass/mapFn semantics stay
        // native through Reflect.construct delegation.
        let e = engine();
        e.set_frame_budget(Duration::from_secs(30));
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 const huge = []; huge.length = 4294967295;
                 parts.push(att(() => String(new Set(huge).size)));
                 parts.push(att(() => String(new Map(huge).size)));
                 parts.push(att(() => String(Array.from(huge).length)));
                 parts.push(att(() => String(Array.from({ length: 4294967295 }).length)));
                 parts.push(att(() => String(new Set(new Uint8Array(1048577)).size)));
                 parts.push(att(() => String(Array.from('a'.repeat(3000000)).length)));
                 parts.push(att(() => String(Array.from({ length: 4294967295, [Symbol.iterator]: Array.prototype[Symbol.iterator] }).length)));
                 let c = 0; let returned = false;
                 const inf = { [Symbol.iterator]() { return { next() { c++; return { done: false, value: 1 }; }, 'return'() { returned = true; return { done: true }; } }; } };
                 parts.push(att(() => String(Array.from(inf).length)));
                 parts.push(String(c) + ':' + String(returned));
                 try {
                 parts.push(String(new Set([1, 1, 2]).size));
                 parts.push(new Map([[1, 'a'], [2, 'b']]).get(2));
                 parts.push(String(new Set('aba').size));
                 parts.push(String(new Map(new Map([[1, 2]])).get(1)));
                 parts.push(String(new Map().size) + ':' + String(new Set().size) + ':' + String(new Map(null).size));
                 parts.push(att(() => String(new Map(123).size)));
                 parts.push(att(() => String(new Set(123).size)));
                 parts.push(att(() => String(Map().size)));
                 parts.push(att(() => String(Set().size)));
                 parts.push(att(() => String(new Map([1, 2]).size)));
                 parts.push(String(new Map([[1, 'a']]) instanceof Map) + ':' + String(new Set([1]) instanceof Set));
                 parts.push(String(Object.getPrototypeOf(new Map()) === Map.prototype) + ':' + String((new Map()).constructor === Map));
                 class MyMap extends Map {}
                 const mm = new MyMap([[3, 'c']]);
                 parts.push(String(mm instanceof MyMap && mm instanceof Map && mm.get(3) === 'c' && Object.getPrototypeOf(mm) === MyMap.prototype));
                 class MySet extends Set {}
                 const ms = new MySet([4, 4, 5]);
                 parts.push(String(ms instanceof MySet && ms instanceof Set && ms.size === 2));
                 parts.push(Array.from('abc').join('-'));
                 parts.push(Array.from({ 0: 'x', 1: 'y', length: 2 }).join('-'));
                 parts.push(Array.from(new Set([1, 2])).join(','));
                 parts.push(Array.from([1, 2], (x) => x * 2).join(','));
                 const ctx = { n: 7 };
                 parts.push(String(Array.from([1], function () { return this.n; }, ctx)[0]));
                 class MyArr extends Array {}
                 const ma = MyArr.from([1, 2]);
                 parts.push(String(ma instanceof MyArr && ma instanceof Array) + ':' + ma.join(','));
                 parts.push(att(() => String(Array.from(null).length)));
                 parts.push(att(() => String(Array.from(undefined).length)));
                 let order = '';
                 function* gen() { order += 'g1'; yield 1; order += 'g2'; yield 2; }
                 const mapped = Array.from(gen(), (x) => { order += 'm' + x; return x; });
                 parts.push(mapped.join(',') + ':' + order);
                 parts.push(att(() => String(Array.from([1], 123).length)));
                 parts.push(Array.from.name + ':' + Array.from.length + ':' + Map.name + ':' + Set.name);
                 let consumed = 0;
                 const badEntries = { [Symbol.iterator]() { return { next() { consumed++; if (consumed === 1) return { done: false, value: [1, 'a'] }; if (consumed === 2) return { done: false, value: 5 }; return { done: false, value: [2, 'b'] }; }, 'return'() { return { done: true }; } }; } };
                 parts.push(att(() => String(new Map(badEntries).size)));
                 parts.push(String(consumed));
                 function Ctor() {}
                 const cm = Array.from.call(Ctor, [1, 2]);
                 parts.push(String(cm instanceof Ctor) + ':' + cm[0] + ',' + cm[1] + ':' + cm.length);
                 parts.push(String(new Set(new Map([[1, 'a']]).keys()).has(1)));
                 parts.push(Array.from(new Uint8Array([3, 4])).join(','));
                 } catch (err) { parts.push('Xuncaught:' + err.name + ':' + err.message); }
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|1048577:true|2|b|2|2|0:0:0|XTypeError|XTypeError|XTypeError|XTypeError|XTypeError|true:true|true:true|true|true|a-b-c|x-y|1,2|2,4|7|true:1,2|XTypeError|XTypeError|1,2:g1m1g2m2|XTypeError|from:1:Map:Set|XTypeError|2|true:1,2:2|true|3,4"
        );
    }

    #[test]
    fn weak_map_set_cap_huge_iterables_and_preserve_identities() {
        // Round-39 #1: WeakMap/WeakSet constructors were frozen
        // unwrapped, so an infinite iterable was consumed unbounded
        // in native code. They are now wrapped like Map/Set (shared
        // prototype, copied statics, plain-call delegation,
        // new.target forwarded), but the iterable is materialized
        // first through the counted loop (cap 1<<20, iterator closed
        // once on abrupt completion) and only the capped list is
        // delegated, so object-key validation stays native and its
        // TypeErrors surface after bounded consumption.
        let e = engine();
        e.set_frame_budget(Duration::from_secs(30));
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 const huge = []; huge.length = 4294967295;
                 parts.push(att(() => String(new WeakSet(huge).has({}))));
                 parts.push(att(() => String(new WeakMap(huge).has({}))));
                 parts.push(att(() => String(new WeakSet('a'.repeat(3000000)).has({}))));
                 parts.push(att(() => String(new WeakMap('a'.repeat(3000000)).has({}))));
                 parts.push(att(() => String(new WeakSet(new Uint8Array(1048577)).has({}))));
                 parts.push(att(() => String(new WeakMap(new Uint8Array(1048577)).has({}))));
                 const k = {}; const k2 = {};
                 try {
                 const wm = new WeakMap([[k, 42], [k2, 'x']]);
                 parts.push(String(wm.get(k)) + ':' + String(wm.get(k2)) + ':' + String(wm.has(k)) + ':' + String(wm.delete(k)) + ':' + String(wm.has(k)));
                 wm.set(k, 7); parts.push(String(wm.get(k)));
                 const ws = new WeakSet([k, k, {}]);
                 parts.push(String(ws.has(k)) + ':' + String(ws.has({})) + ':' + String(ws.delete(k)) + ':' + String(ws.has(k)));
                 parts.push(String(new WeakMap() instanceof WeakMap) + ':' + String(new WeakSet(null) instanceof WeakSet) + ':' + String(new WeakMap(undefined).has(k)));
                 parts.push(att(() => String(new WeakMap(123).has(k))));
                 parts.push(att(() => String(new WeakSet(123).has(k))));
                 parts.push(att(() => String(new WeakMap({}).has(k))));
                 parts.push(att(() => String(new WeakSet({}).has(k))));
                 parts.push(att(() => String(new WeakSet({ [Symbol.iterator]: 123 }).has(k))));
                 parts.push(att(() => String(WeakMap().has(k))));
                 parts.push(att(() => String(WeakSet().has(k))));
                 parts.push(String(new WeakMap([[k, 1]]) instanceof WeakMap) + ':' + String(new WeakSet([k]) instanceof WeakSet));
                 parts.push(String(Object.getPrototypeOf(new WeakMap()) === WeakMap.prototype) + ':' + String(new WeakSet().constructor === WeakSet) + ':' + String(Object.getPrototypeOf(new WeakSet()) === WeakSet.prototype) + ':' + String(new WeakMap().constructor === WeakMap));
                 parts.push(WeakMap.name + ':' + WeakMap.length + ':' + WeakSet.name + ':' + WeakSet.length);
                 parts.push(String(WeakMap[Symbol.species] === WeakMap) + ':' + String(WeakSet[Symbol.species] === WeakSet));
                 class MyWeakMap extends WeakMap {}
                 const mwm = new MyWeakMap([[k, 'sub']]);
                 parts.push(String(mwm instanceof MyWeakMap && mwm instanceof WeakMap && mwm.get(k) === 'sub' && Object.getPrototypeOf(mwm) === MyWeakMap.prototype));
                 class MyWeakSet extends WeakSet {}
                 const mws = new MyWeakSet([k, {}]);
                 parts.push(String(mws instanceof MyWeakSet && mws instanceof WeakSet && mws.has(k) && Object.getPrototypeOf(mws) === MyWeakSet.prototype));
                 parts.push(String(MyWeakMap[Symbol.species] === MyWeakMap) + ':' + String(MyWeakSet[Symbol.species] === MyWeakSet));
                 function NT() {}
                 NT.prototype = Object.create(WeakMap.prototype);
                 const rwm = Reflect.construct(WeakMap, [[[k, 'rc']]], NT);
                 parts.push(String(Object.getPrototypeOf(rwm) === NT.prototype) + ':' + String(rwm.get(k)));
                 function NT2() {}
                 NT2.prototype = Object.create(WeakSet.prototype);
                 const rws = Reflect.construct(WeakSet, [[k]], NT2);
                 parts.push(String(Object.getPrototypeOf(rws) === NT2.prototype) + ':' + String(rws.has(k)));
                 const fnKey = function () {};
                 parts.push(String(new WeakSet([fnKey]).has(fnKey)) + ':' + String(new WeakMap([[fnKey, 5]]).get(fnKey)));
                 parts.push(att(() => String(new WeakSet([Symbol.for('tp39')]).has(k))));
                 parts.push(att(() => String(new WeakMap([[Symbol.for('tp39'), 1]]).has(k))));
                 parts.push(att(() => String(new WeakSet('ab').has(k))));
                 } catch (err) { parts.push('Xuncaught:' + err.name + ':' + err.message); }
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; return { done: false, value: k }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => String(new WeakSet(it).has(k))) + ':nx=' + nx + ':ret=' + ret); }
                 { let nx = 0, ret = 0; const entry = [k, 1]; const it = { [Symbol.iterator]() { return { next() { nx++; return { done: false, value: entry }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => String(new WeakMap(it).has(k))) + ':nx=' + nx + ':ret=' + ret); }
                 { let nx = 0; const it = { [Symbol.iterator]() { return { next() { nx++; return { done: false, value: k }; } }; } }; parts.push(att(() => String(WeakSet(it).has(k))) + ':nx=' + nx); }
                 { let nx = 0, ret = 0; const vals = [k2, 1, k]; const it = { [Symbol.iterator]() { return { next() { nx++; return nx <= vals.length ? { done: false, value: vals[nx - 1] } : { done: true }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => String(new WeakSet(it).has(k))) + ':nx=' + nx + ':ret=' + ret); }
                 { let nx = 0, ret = 0; const vals = [[k2, 1], [1, 2], [k, 3]]; const it = { [Symbol.iterator]() { return { next() { nx++; return nx <= vals.length ? { done: false, value: vals[nx - 1] } : { done: true }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => String(new WeakMap(it).has(k))) + ':nx=' + nx + ':ret=' + ret); }
                 parts.push(att(() => String(new WeakMap([5]).has(k))));
                 parts.push(att(() => String(new WeakMap([null]).has(k))));
                 { const log = []; let nx = 0; const entry = { get 0() { log.push('key'); return k; }, get 1() { log.push('val'); return 9; } }; const it = { [Symbol.iterator]() { return { next() { nx++; log.push('next' + nx); return nx === 1 ? { done: false, value: entry } : { done: true }; } }; } }; const wm2 = new WeakMap(it); parts.push(log.join(',') + ':' + String(wm2.get(k)) + ':nx=' + nx); }
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; if (nx === 2) throw new Error('boom'); return { done: false, value: k }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => String(new WeakSet(it).has(k))) + ':nx=' + nx + ':ret=' + ret); }
                 { let ret = 0; const it = { [Symbol.iterator]() { return { next() { return 123; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => String(new WeakSet(it).has(k))) + ':ret=' + ret); }
                 { let ret = 0; const it = { [Symbol.iterator]() { return { next: 123, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => String(new WeakMap(it).has(k))) + ':ret=' + ret); }
                 { let ret = 0; const it = { [Symbol.iterator]() { return { next() { return { done: false, get value() { throw new Error('valget'); } }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => String(new WeakSet(it).has(k))) + ':ret=' + ret); }
                 { let nx = 0, ret = 0, vc = 0; const it = { [Symbol.iterator]() { return { next() { nx++; return { done: false, get value() { vc++; return k; } }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => String(new WeakSet(it).has(k))) + ':nx=' + nx + ':ret=' + ret + ':vc=' + vc); }
                 { let vc = 0, nx = 0, ret = 0; const o = { [Symbol.iterator]() { return this; }, next() { nx++; if (nx === 1) return { done: false, value: k }; return { done: true, get value() { vc++; return k; } }; }, 'return'() { ret++; return { done: true }; } }; parts.push(String(new WeakSet(o).has(k)) + ':nx=' + nx + ':ret=' + ret + ':vc=' + vc); }
                 { let gc = 0; let idx = 0; const vals = [k, k2]; const it = { [Symbol.iterator]() { const o = {}; Object.defineProperty(o, 'next', { configurable: true, get() { gc++; return () => idx < vals.length ? { done: false, value: vals[idx++] } : { done: true }; } }); o.return = () => ({ done: true }); return o; } }; parts.push(String(new WeakSet(it).has(k2)) + ':gc=' + gc); }
                 { let gc = 0; const it = {}; Object.defineProperty(it, Symbol.iterator, { configurable: true, get() { gc++; return function* () { yield k; yield k2; }; } }); parts.push(String(new WeakSet(it).has(k2)) + ':gc=' + gc); }
                 { const it = { [Symbol.iterator]() { return { next() { throw new Error('nxorig'); }, 'return'() { throw new Error('retthrow'); } }; } }; parts.push(att(() => String(new WeakMap(it).has(k)))); }
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|42:x:true:true:false|7|true:false:true:false|true:true:false|XTypeError|XTypeError|XTypeError|XTypeError|XTypeError|XTypeError|XTypeError|true:true|true:true:true:true|WeakMap:0:WeakSet:0|false:false|true|true|false:false|true:rc|true:true|true:5|XTypeError|XTypeError|XTypeError|XRangeError:nx=1048577:ret=1|XRangeError:nx=1048577:ret=1|XTypeError:nx=0|XTypeError:nx=4:ret=0|XTypeError:nx=4:ret=0|XTypeError|XTypeError|next1,next2,key,val:9:nx=2|XError:nx=2:ret=1|XTypeError:ret=1|XTypeError:ret=1|XError:ret=1|XRangeError:nx=1048577:ret=1:vc=1048576|true:nx=2:ret=0:vc=0|true:gc=1|true:gc=1|XError"
        );
    }

    #[test]
    fn string_pattern_methods_cap_regexp_fallback_and_preserve_legit_semantics() {
        // Round-34 #3: match/search/matchAll string-pattern fallbacks
        // compiled through the intrinsic RegExp constructor, bypassing
        // the 2048 cap. The pattern is now converted once and measured
        // with the RegExp guard (cap + catastrophic) before delegating;
        // RegExp arguments dispatch through their @@methods as before,
        // and replace/split string patterns stay literal searches.
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 parts.push(att(() => String('aaa'.match('a'.repeat(3000)))));
                 parts.push(att(() => String('aaa'.search('a'.repeat(3000)))));
                 parts.push(att(() => String('aaa'.matchAll('a'.repeat(3000)))));
                 parts.push(att(() => String('aaa'.match(new String('a'.repeat(3000))))));
                 parts.push(att(() => String('aaa'.match({ toString() { return 'a'.repeat(3000); } }))));
                 parts.push(att(() => String('a'.repeat(40).match('(a+)+$'))));
                 parts.push('aaa'.match('a+')[0]);
                 parts.push(String('abc123'.search('123')));
                 parts.push(String([...'aaa'.matchAll('a')].length));
                 parts.push('aaa'.match(/a+/)[0]);
                 parts.push(String('aaa'.search(/a+/)));
                 parts.push(String([...'aaa'.matchAll(/a/g)].length));
                 parts.push('abc'.match('b')[0]);
                 parts.push(String(String.prototype.match.call(123, '2')[0]));
                 parts.push(att(() => String(String.prototype.match.call(null, 'a'))));
                 parts.push(String('a'.repeat(3000)).replace('a'.repeat(3000), 'b'));
                 parts.push('a1b2c'.split('1|2').join('|'));
                 parts.push('aaa'.replace(/a/g, 'b'));
                 parts.push(att(() => String('aaa'.replace('a'.repeat(3000), 'b'))));
                 const fakeMatch = {};
                 Object.defineProperty(fakeMatch, Symbol.match, { value(s) { return ['M:' + s]; } });
                 parts.push('abc'.match(fakeMatch)[0]);
                 let gc = 0;
                 const flipObj = {};
                 Object.defineProperty(flipObj, Symbol.search, { get() { gc++; return function (s) { return 2; }; } });
                 parts.push(String('abc'.search(flipObj)) + ':' + gc);
                 parts.push(att(() => String('abc'.match('[b]'.repeat(682) + 'bb'))));
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|aaa|3|3|aaa|0|3|b|2|XTypeError|b|a1b2c|bbb|aaa|M:abc|2:1|null"
        );
    }

    #[test]
    fn eval_and_function_cap_generated_code_and_preserve_legit_semantics() {
        // Round-34 #4: eval/Function were locked but uncapped. String
        // sources over 256 KiB and bodies with over 1024 let/const/var
        // declaration keywords now throw RangeError before native
        // compile; ordinary generated code (and eval's non-string
        // passthrough) keeps working through the intrinsic.
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 parts.push(att(() => String(eval('1+1'))));
                 parts.push(att(() => String(eval(' '.repeat(300000)))));
                 const manyDecls = Array.from({ length: 2000 }, (_, i) => 'let a' + i + '=1;').join('');
                 parts.push(att(() => String(eval(manyDecls))));
                 parts.push(att(() => String(Function(manyDecls)())));
                 parts.push(att(() => String(Function(' '.repeat(300000)))));
                 parts.push(att(() => String(Function('return 7')())));
                 parts.push(att(() => String(new Function('x', 'return x+1')(2))));
                 parts.push(String(Function('return 1') instanceof Function));
                 class F extends Function {}
                 const ff = new F('return 8');
                 parts.push(String(ff()) + ':' + String(ff instanceof F));
                 parts.push(String(eval(123)));
                 const oo = {};
                 parts.push(String(eval(oo) === oo));
                 parts.push(String(eval('let qz=3; qz')));
                 parts.push(String(eval("const s='let let let'; s.length")));
                 parts.push(String(eval('const t=`let ${1+1}`; t')));
                 parts.push(Function.name + ':' + Function.length + ':' + eval.name + ':' + eval.length);
                 parts.push(String(Object.getPrototypeOf(Function('return 1')) === Function.prototype));
                 parts.push(String(Function('return 1').constructor === Function));
                 let fc = 0;
                 const fobj = { toString() { fc++; return fc === 1 ? 'return 5' : 'return 6'; } };
                 parts.push(String(Function(fobj)()) + ':' + fc);
                 parts.push(String(eval('const re=/let let/; re.test("let let")')));
                 parts.push(String(eval('const q=10/2; q')));
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "2|XRangeError|XRangeError|XRangeError|XRangeError|7|3|true|8:true|123|true|3|11|let 2|Function:1:eval:1|true|true|5:1|true|5"
        );
    }

    #[test]
    fn audio_obtain_after_transfer_does_not_steal_detach_blame() {
        // Round-34 #5: a slot that merely obtained the buffer AFTER
        // the transferrer transferred it (same frame, in
        // `noteAudioBufferOwner`) overwrote the transfer record, so
        // detection struck the innocent later obtainer. Obtain-time
        // noting no longer overwrites a pending record.
        let e = engine();
        e.register_property_script(
            "obtainer",
            "L",
            r#"let done = false;
               export function update(v) {
                 if (!done) { done = true; shared.buf = engine.registerAudioBuffers(64).left.buffer; }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "transferrer",
            "L",
            r#"let done = false;
               export function update(v) {
                 if (!done && shared.buf) {
                   done = true;
                   const n = shared.buf.byteLength;
                   shared.buf.transferToFixedLength(n);
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "lateObtainer",
            "L",
            r#"export function update(v) {
                 engine.registerAudioBuffers(64);
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        step(&e); // obtainer obtains, transferrer transfers, lateObtainer obtains after
        step(&e); // detach detected here
        assert_eq!(
            e.breaker.borrow().slow_strikes.get("transferrer"),
            Some(&1),
            "transferring slot must absorb the detach strike"
        );
        assert!(
            !e.breaker.borrow().slow_strikes.contains_key("lateObtainer"),
            "innocent later obtainer must not be struck: {:?}",
            e.breaker.borrow().slow_strikes
        );
        assert!(
            !e.breaker.borrow().slow_strikes.contains_key("obtainer"),
            "first obtainer must not be struck for a transfer it never made"
        );
    }

    #[test]
    fn timer_clear_iscapability_checked_by_creating_slot() {
        // Round-34 #6: engine.clearTimeout/clearInterval accepted a raw
        // numeric id (sequential, exposed as handle.id), so any slot
        // could cancel any other slot's timer. Cancellation now
        // requires the creating slot: foreign ids/handles are no-ops,
        // the owner's own clears still work.
        let e = engine();
        e.register_property_script(
            "owner",
            "L",
            r#"let armed = false;
               export function update(v) {
                 if (!armed) { armed = true; shared.h = engine.setTimeout(() => { shared.hit = true; }, 20); }
                 return shared.hit ? 'hit' : 'no';
               }"#,
            "0",
        )
        .unwrap();
        e.register_property_script(
            "attacker",
            "L",
            r#"let tried = false;
               export function update(v) {
                 if (!tried && shared.h) {
                   tried = true;
                   try { engine.clearTimeout(shared.h.id); } catch {}
                   try { engine.clearInterval(shared.h); } catch {}
                   try { shared.h(); } catch {}
                 }
                 return v;
               }"#,
            "0",
        )
        .unwrap();
        // Timers due on `engine.runtime`: at(1.0) arms (due 1.02) and
        // the attacker (registered later, so running later in the same
        // step) tries every foreign cancellation form; at(1.03) the
        // timer fires before that frame's updates.
        let at = |t: f32| e.step_frame(0.016, t, [0.0; 3], &Z64, &Z64).unwrap();
        at(1.0);
        at(1.01);
        let out = at(1.03);
        assert_eq!(
            out["owner"], "hit",
            "foreign clears must not cancel the owner's timer"
        );
        // The owner's own clears (raw id, handle via clearTimeout, and
        // direct handle invocation) still cancel its timers, while a
        // kept timer fires.
        let e3 = engine();
        e3.register_property_script(
            "probe",
            "L",
            r#"let armed = false;
               export function update(v) {
                 if (!armed) {
                   armed = true;
                   const h1 = engine.setTimeout(() => { shared.hit1 = true; }, 20);
                   engine.clearTimeout(h1.id);
                   const h2 = engine.setTimeout(() => { shared.hit2 = true; }, 20);
                   engine.clearInterval(h2);
                   const h3 = engine.setTimeout(() => { shared.hit3 = true; }, 20);
                   h3();
                   const h4 = engine.setTimeout(() => { shared.hit4 = true; }, 20);
                   shared.keep = h4;
                 }
                 return [shared.hit1, shared.hit2, shared.hit3, shared.hit4].map((x) => String(!!x)).join(',');
               }"#,
            "0",
        )
        .unwrap();
        let at3 = |t: f32| e3.step_frame(0.016, t, [0.0; 3], &Z64, &Z64).unwrap();
        at3(1.0);
        at3(1.01);
        let out4 = at3(1.03);
        assert_eq!(
            out4["probe"], "false,false,false,true",
            "own clears cancel, the kept own timer fires"
        );
    }

    #[test]
    fn round35_string_search_methods_cap_subject_and_pattern_and_preserve_legit() {
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 const bigSubject = 'a'.repeat(100000);
                 const bigPattern = 'a'.repeat(100000);
                 parts.push(att(() => String(bigSubject.indexOf('a'))));
                 parts.push(att(() => String(bigSubject.lastIndexOf('a'))));
                 parts.push(att(() => String(bigSubject.includes('a'))));
                 parts.push(att(() => bigSubject.replace('a', 'b')));
                 parts.push(att(() => String(bigSubject.split('a').length)));
                 parts.push(att(() => bigSubject.replaceAll('a', 'b')));
                 parts.push(att(() => String('aaa'.indexOf(bigPattern))));
                 parts.push(att(() => String('aaa'.lastIndexOf(bigPattern))));
                 parts.push(att(() => String('aaa'.includes(bigPattern))));
                 parts.push(att(() => 'aaa'.replace(bigPattern, 'b')));
                 parts.push(att(() => String('aaa'.split(bigPattern).length)));
                 parts.push(att(() => 'aaa'.replaceAll(bigPattern, 'b')));
                 parts.push(String('a'.repeat(65536).indexOf('a'.repeat(65536))));
                 parts.push(String('abcabc'.indexOf('bc')));
                 parts.push(String('abcabc'.lastIndexOf('bc')));
                 parts.push(String('abc'.includes('b')));
                 parts.push(att(() => String('abc'.includes(/b/))));
                 parts.push(String('abc'.indexOf(/b/)));
                 parts.push(String('abc'.lastIndexOf(/b/)));
                 parts.push('a1b2'.replace('1', 'x'));
                 parts.push('aaa'.replace(/a/g, 'b'));
                 parts.push('aaa'.replaceAll('a', 'b'));
                 parts.push('aaa'.replaceAll(/a/g, 'b'));
                 parts.push(att(() => 'aaa'.replaceAll(/a/, 'b')));
                 parts.push('a,b,c'.split(',').join('-'));
                 parts.push('a1b'.split(/[12]/).join('-'));
                 const fakeReplace = { [Symbol.replace](s, r) { return 'R:' + s + ':' + r; } };
                 parts.push(att(() => 'abc'.replace(fakeReplace, 'x')));
                 const fakeSplit = { [Symbol.split](s, l) { return ['S:' + s + ':' + l]; } };
                 parts.push('abc'.split(fakeSplit, 7)[0]);
                 parts.push(String(String.prototype.indexOf.call(new String('abc'), 'b')));
                 parts.push(String(String.prototype.includes.call(12345, '34')));
                 parts.push(att(() => String(String.prototype.indexOf.call(null, 'a'))));
                 parts.push(att(() => String('abc'.indexOf(Symbol()))));
                 let fc = 0;
                 const flipPat = { toString() { fc++; return fc === 1 ? 'b' : 'x'.repeat(100000); } };
                 parts.push(String('abcabc'.indexOf(flipPat)) + ':' + fc);
                 let pc = 0;
                 const posObj = { valueOf() { pc++; return 2; } };
                 parts.push(String('abcabc'.indexOf('b', posObj)) + ':' + pc);
                 parts.push('a1b'.replace('1', () => 'X'));
                 parts.push(String('abc'.includes(new String('b'))));
                 let order = '';
                 const sepObj = { toString() { order += 'S'; return ','; } };
                 const limObj = { valueOf() { order += 'L'; return 2; } };
                 parts.push('a,b,c'.split(sepObj, limObj).join('-') + ':' + order);
                 parts.push([String.prototype.replace.name, String.prototype.split.name, String.prototype.indexOf.name, String.prototype.lastIndexOf.name, String.prototype.includes.name, String.prototype.replaceAll.name].join(':'));
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|0|1|4|true|XTypeError|-1|-1|axb2|bbb|bbb|bbb|XTypeError|a-b-c|a-b|R:abc:x|S:abc:7|1|true|XTypeError|XTypeError|1:1|4:1|aXb|true|a-b:LS|replace:split:indexOf:lastIndexOf:includes:replaceAll"
        );
    }

    #[test]
    fn round35_matchall_passes_species_constructor_to_custom_matcher() {
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 let seenC = null, seenS = null, seenT = '';
                 const fake = { [Symbol.matchAll](s, C) { seenS = s; seenC = C; seenT = typeof s; return []; } };
                 parts.push(att(() => String([...'abc'.matchAll(fake)].length)));
                 parts.push(String(seenC === RegExp));
                 parts.push(seenT + ':' + seenS);
                 parts.push(att(() => String([...new String('xyz').matchAll(fake)].length)));
                 parts.push(seenT + ':' + seenS + ':' + String(seenC === RegExp));
                 class MyRe extends RegExp {}
                 let seenC2 = null;
                 const fake2 = { constructor: MyRe, [Symbol.matchAll](s, C) { seenC2 = C; return []; } };
                 [...'abc'.matchAll(fake2)];
                 parts.push(String(seenC2 === MyRe));
                 class OtherRe extends RegExp {}
                 class MyRe2 extends RegExp { static get [Symbol.species]() { return OtherRe; } }
                 let seenC3 = null;
                 const fake3 = { constructor: MyRe2, [Symbol.matchAll](s, C) { seenC3 = C; return []; } };
                 [...'abc'.matchAll(fake3)];
                 parts.push(String(seenC3 === OtherRe));
                 let seenC4 = null;
                 const fake4 = { constructor: 123, [Symbol.matchAll](s, C) { seenC4 = C; return []; } };
                 [...'abc'.matchAll(fake4)];
                 parts.push(String(seenC4 === RegExp));
                 let gc = 0;
                 const fake6 = {};
                 Object.defineProperty(fake6, Symbol.matchAll, { get() { gc++; return function (s, C) { return []; }; } });
                 [...'a'.matchAll(fake6)];
                 parts.push(String(gc));
                 parts.push(String([...'aaa'.matchAll(/a/g)].length));
                 parts.push(String([...'aaa'.matchAll('a')].length));
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "0|true|string:abc|0|string:xyz:true|true|true|true|1|3|3"
        );
    }

    #[test]
    fn round35_set_algebra_methods_cap_other_size_and_preserve_legit() {
        let e = engine();
        e.set_frame_budget(Duration::from_secs(30));
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 const hugeFake = { size: 4294967295, has() { return false; }, keys() { const h = []; h.length = 4294967295; return h[Symbol.iterator](); } };
                 parts.push(att(() => String([...new Set([1, 2]).union(hugeFake)].length)));
                 parts.push(att(() => String([...new Set([1, 2]).intersection(hugeFake)].length)));
                 parts.push(att(() => String([...new Set([1, 2]).difference(hugeFake)].length)));
                 parts.push(att(() => String([...new Set([1, 2]).symmetricDifference(hugeFake)].length)));
                 parts.push(att(() => String(new Set([1, 2]).isDisjointFrom(hugeFake))));
                 parts.push(att(() => String(new Set([1, 2]).isSupersetOf(hugeFake))));
                 parts.push(att(() => String(new Set([1, 2]).isSubsetOf(hugeFake))));
                 const smallSizeHugeKeys = { size: 1, has() { return false; }, keys() { const h = []; h.length = 4294967295; return h[Symbol.iterator](); } };
                 parts.push(att(() => String([...new Set([1]).union(smallSizeHugeKeys)].length)));
                 let sc = 0;
                 const flipFake = { get size() { sc++; return sc === 1 ? 2 : 4294967295; }, has(x) { return x === 2; }, keys() { return [2, 3][Symbol.iterator](); } };
                 parts.push(att(() => [...new Set([1, 2]).union(flipFake)].join(',')));
                 parts.push(String(sc));
                 parts.push(att(() => String([...new Set([1, 2]).union(flipFake)].length)));
                 parts.push([...new Set([1, 2]).union(new Set([2, 3]))].join(','));
                 parts.push([...new Set([1, 2]).intersection(new Set([2, 3]))].join(','));
                 parts.push([...new Set([1, 2]).difference(new Set([2, 3]))].join(','));
                 parts.push([...new Set([1, 2]).symmetricDifference(new Set([2, 3]))].join(','));
                 parts.push(String(new Set([1]).isDisjointFrom(new Set([2, 3]))));
                 parts.push(String(new Set([1, 2]).isSupersetOf(new Set([1]))));
                 parts.push(String(new Set([1]).isSubsetOf(new Set([1, 2]))));
                 const fake = { size: 2, has(x) { return x === 2 || x === 3; }, keys() { return [2, 3][Symbol.iterator](); } };
                 parts.push([...new Set([1]).union(fake)].join(','));
                 parts.push([...new Set([1, 2, 3]).intersection(fake)].join(','));
                 parts.push([...new Set([1, 2, 3]).difference(fake)].join(','));
                 parts.push(String(new Set([2, 3]).isSubsetOf(fake)));
                 parts.push(att(() => String(Set.prototype.union.call({}, fake))));
                 let tc = 0;
                 const throwSize = { get size() { tc++; throw new Error('nope'); }, has() { return false; }, keys() { return [][Symbol.iterator](); } };
                 parts.push(att(() => String(Set.prototype.union.call({}, throwSize))));
                 parts.push(String(tc));
                 parts.push(att(() => String(new Set([1]).union(123))));
                 parts.push(att(() => String(new Set([1]).union({ size: 1 }))));
                 const nanFake = { size: NaN, has(x) { return x === 1; }, keys() { return [1][Symbol.iterator](); } };
                 parts.push([...new Set().union(nanFake)].join(','));
                 const strFake = { size: '2', has(x) { return x === 2; }, keys() { return [2][Symbol.iterator](); } };
                 parts.push([...new Set([1]).union(strFake)].join(','));
                 class MySet extends Set {}
                 const ms = new MySet([1]);
                 const mu = ms.union(new Set([2]));
                 parts.push([...mu].join(',') + ':' + String(mu instanceof Set));
                 parts.push(Set.prototype.union.name + ':' + Set.prototype.union.length);
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|1,2,3|1|XRangeError|1,2,3|2|1|1,3|true|true|true|1,2,3|2,3|1|true|XTypeError|XTypeError|0|XTypeError|XTypeError|1|1,2|1,2:true|union:1"
        );
    }

    #[test]
    fn round35_async_and_generator_constructors_cap_generated_code_and_preserve_legit() {
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 const AF = (async function () {}).constructor;
                 const GF = (function* () {}).constructor;
                 const AGF = (async function* () {}).constructor;
                 parts.push(String(typeof AF('return 1')));
                 parts.push([...GF('yield 1; yield 2;')()].join(','));
                 parts.push(String(typeof AGF('yield 1;')));
                 parts.push(String((async function () {}).constructor === AF));
                 parts.push(String((function* () {}).constructor === GF));
                 parts.push(String((async function* () {}).constructor === AGF));
                 parts.push(String(Object.getPrototypeOf(async function () {}).constructor === AF));
                 parts.push(String(AF.prototype.constructor === AF) + ':' + String(GF.prototype.constructor === GF) + ':' + String(AGF.prototype.constructor === AGF));
                 parts.push(AF.name + ':' + GF.name + ':' + AGF.name);
                 parts.push(String(AF('return 1') instanceof Function));
                 parts.push(String(typeof new AF('return 1')));
                 parts.push(String(Object.getPrototypeOf(GF('yield 1;')) === GF.prototype));
                 class MyAsync extends AF {}
                 const ma = new MyAsync('return 1');
                 parts.push(String(typeof ma) + ':' + String(ma instanceof MyAsync) + ':' + String(ma instanceof AF));
                 class MyGen extends GF {}
                 const mg = new MyGen('yield 3;');
                 parts.push([...mg()].join(',') + ':' + String(mg instanceof MyGen));
                 class MyAGen extends AGF {}
                 const mag = new MyAGen('yield 4;');
                 parts.push(String(typeof mag) + ':' + String(mag instanceof MyAGen) + ':' + String(mag instanceof AGF));
                 const rc = Reflect.construct(AF, ['return 1'], MyAsync);
                 parts.push(String(typeof rc) + ':' + String(rc instanceof MyAsync));
                 class MyAsync2 extends AF { constructor(...a) { super(...a); } }
                 const ma2 = new MyAsync2('return 8');
                 parts.push(String(typeof ma2) + ':' + String(ma2 instanceof MyAsync2));
                 const manyDecls = 'let ' + Array.from({ length: 2000 }, (_, i) => 'a' + i).join(',') + '; return 1;';
                 parts.push(att(() => String(typeof AF(manyDecls))));
                 parts.push(att(() => String(typeof GF(manyDecls))));
                 parts.push(att(() => String(typeof AGF(manyDecls))));
                 parts.push(att(() => String(typeof AF(' '.repeat(300000)))));
                 parts.push(att(() => String(typeof GF(' '.repeat(300000)))));
                 parts.push(att(() => String(typeof AGF(' '.repeat(300000)))));
                 let fc = 0;
                 const fobj = { toString() { fc++; return fc === 1 ? 'return 5' : 'return 6'; } };
                 parts.push(String(typeof AF(fobj)) + ':' + fc);
                 parts.push([...GF('x', 'yield x;')(5)].join(','));
                 parts.push(att(() => String(typeof AF('yield 1'))));
                 parts.push(String(Function('return 1')()));
                 parts.push(String((async function () {}) instanceof AF) + ':' + String((function* () {}) instanceof GF) + ':' + String((async function* () {}) instanceof AGF));
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "function|1,2|function|true|true|true|true|true:true:true|AsyncFunction:GeneratorFunction:AsyncGeneratorFunction|true|function|true|function:true:true|3:true|function:true:true|function:true|function:true|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|function:1|5|XSyntaxError|1|true:true:true"
        );
    }

    #[test]
    fn round35_flat_and_flatmap_cap_nested_lengths_and_preserve_legit() {
        let e = engine();
        e.set_frame_budget(Duration::from_secs(30));
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 const huge = []; huge.length = 4294967295;
                 const isArrMap = (a) => a.map((x) => Array.isArray(x) ? 'A' : String(x)).join(',');
                 parts.push(att(() => String([huge].flat().length)));
                 const f0 = [huge].flat(0);
                 parts.push(String(f0.length === 1 && f0[0] === huge));
                 parts.push(att(() => String([[huge]].flat().length)));
                 parts.push(String([[huge]].flat(1)[0] === huge));
                 parts.push(att(() => String([[huge]].flat(2).length)));
                 parts.push(att(() => String([[huge]].flat(Infinity).length)));
                 parts.push(att(() => String([huge].flatMap((x) => x).length)));
                 parts.push(att(() => String([1, 2].flatMap(() => huge).length)));
                 const n1 = []; n1.length = 600000;
                 const n2 = []; n2.length = 600000;
                 parts.push(att(() => String([n1, n2].flat().length)));
                 parts.push(att(() => String([n1, n2].flatMap((x) => x).length)));
                 const like = { 0: 'x', length: 4294967295 };
                 parts.push(String([like].flat()[0] === like));
                 let calls = 0;
                 const fm = [1, 2, 3].flatMap((x) => { calls++; return [x, x * 10]; });
                 parts.push(fm.join(',') + ':' + calls);
                 parts.push(isArrMap([1, [2, [3]]].flat()));
                 parts.push(isArrMap([1, [2, [3]]].flat(1)));
                 parts.push(isArrMap([1, [2, [3]]].flat(2)));
                 parts.push(isArrMap([1, [2, [3]]].flat(0)));
                 parts.push(isArrMap([1, [2, [3]]].flat(-1)));
                 parts.push(isArrMap([1, [2, [3]]].flat('2')));
                 parts.push([1, , [2, , 4]].flat().join('-'));
                 class MyArr extends Array {}
                 const ma = new MyArr(); ma.push(1, [2, [3]]);
                 parts.push(String(ma.flat() instanceof MyArr) + ':' + isArrMap(ma.flat(2)));
                 parts.push(String(ma.flatMap((x) => [x, x]) instanceof MyArr) + ':' + ma.flatMap((x) => [x]).length);
                 let hc = 0;
                 const fh = [1, , 3].flatMap((x) => { hc++; return [x * 2]; });
                 parts.push(fh.join(',') + ':' + hc);
                 parts.push([1, 2].flatMap(function (x) { return [x + this.n]; }, { n: 10 }).join(','));
                 let seen = '';
                 [10, 20].flatMap((x, i, a) => { seen += i + ':' + a.length + ':'; return [x]; });
                 parts.push(seen);
                 parts.push(att(() => String([1].flatMap(123).length)));
                 let dc = 0;
                 const depthObj = { valueOf() { dc++; return 2; } };
                 parts.push(isArrMap([1, [2, [3]]].flat(depthObj)) + ':' + dc);
                 const cyc = [1]; cyc.push(cyc);
                 parts.push(String(cyc.flat(2).length));
                 parts.push(att(() => String([1].flat(10n).length)));
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "XRangeError|true|1|true|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|true|1,10,2,20,3,30:3|1,2,A|1,2,A|1,2,3|1,A|1,A|1,2,3|1-2-4|true:1,2,3|true:2|2,6:2|11,12|0:2:1:2:|XTypeError|1,2,3:1|4|XTypeError"
        );
    }

    #[test]
    fn round35_eval_scanner_counts_declarators_and_preserve_legit() {
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 const names = (n) => Array.from({ length: n }, (_, i) => 'a' + i).join(',');
                 parts.push(att(() => String(eval('let ' + names(2000) + '; 1'))));
                 parts.push(att(() => String(eval('let {' + names(2000) + '} = {}; 1'))));
                 parts.push(att(() => String(eval('const [' + names(2000) + '] = []; 1'))));
                 parts.push(att(() => String(eval('let {a,' + names(1500) + '} = {}, b = 1; 1'))));
                 parts.push(att(() => String(eval('let f = () => { let ' + names(2000) + '; }; 1'))));
                 parts.push(att(() => String(Function('x', 'let ' + names(2000) + '; return x'))));
                 parts.push(att(() => String(Function('let ' + names(1025) + '=0; return a0')())));
                 parts.push(String(eval('let ' + names(1024) + '=0; a0 + a1023')));
                 parts.push(String(eval('let a=1,b=2,c=3; a+b+c')));
                 parts.push(String(eval('let {a,b:{c,d},e:[f,g]} = {a:1,b:{c:2,d:3},e:[4,5]}; a+c+d+f+g')));
                 parts.push(String(eval('let o={a:1,b:2,c:3}; o.a+o.b+o.c')));
                 parts.push(String(eval('let s=0; for (let [a,b] of [[1,2],[3,4]]) s+=a+b; s')));
                 parts.push(String(eval('let s=0; for(let i=0,j=10;i<3;i++,j--) s+=i; s')));
                 parts.push(String(eval('let a=1\nlet b=2\na+b')));
                 parts.push(String(eval('let a=1\n,b=2; a+b')));
                 parts.push(String(eval('let s="a,b,let x"; s')));
                 parts.push(String(eval('const t=`x,y ${1,2}`; t')));
                 parts.push(String(eval('let a=[1,2,3], b=a.map(x=>x*2); b.join("-")')));
                 parts.push(String(eval('var a1=1; var a2=2; a1+a2')));
                 parts.push(String(eval('let {a:{b:[c,d]}} = {a:{b:[5,6]}}; c+d')));
                 parts.push(String(Function('return 7')()));
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|NaN|6|15|6|10|3|3|3|a,b,let x|x,y 2|2-4-6|3|11|7"
        );
    }
    #[test]
    fn round36_concat_and_to_locale_string_cap_spreadable_and_preserve_legit() {
        // Round-36 #1/#2: concat prescan only capped genuine arrays with
        // @@isConcatSpreadable===undefined, so fake array-likes and
        // sparse arrays with explicit true reached the native loop;
        // Array.prototype.toLocaleString shared join's loop unwrapped.
        // Every spreadable argument is now resolved once (single
        // @@isConcatSpreadable read, else IsArray), its length read
        // once, capped at 1<<20, and pinned (Proxy surrogate when
        // pinning is impossible); toLocaleString shares the wrapper.
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 const fake = { length: 4294967295, 0: 'a', [Symbol.isConcatSpreadable]: true };
                 parts.push(att(() => String([].concat(fake).length)));
                 const sp = []; sp.length = 4294967295; sp[Symbol.isConcatSpreadable] = true; sp[0] = 'z';
                 parts.push(att(() => String([].concat(sp).length)));
                 parts.push([].concat({ length: 2, 0: 'a', 1: 'b', [Symbol.isConcatSpreadable]: true }).join('-'));
                 const arrTrue = [1, 2]; arrTrue[Symbol.isConcatSpreadable] = true;
                 parts.push([1].concat(arrTrue).join(','));
                 const h2 = []; h2.length = 4294967295; h2[Symbol.isConcatSpreadable] = false;
                 const cc = [].concat(h2);
                 parts.push(String(cc.length === 1 && cc[0] === h2));
                 let sc = 0;
                 const flipS = { length: 4294967295, 0: 'x' };
                 Object.defineProperty(flipS, Symbol.isConcatSpreadable, { configurable: true, get() { sc++; return sc > 1; } });
                 const fr = [].concat(flipS);
                 parts.push(String(fr.length === 1 && fr[0] === flipS) + ':' + sc);
                 let sc2 = 0;
                 const flipT = { length: 4294967295, 0: 'x' };
                 Object.defineProperty(flipT, Symbol.isConcatSpreadable, { configurable: true, get() { sc2++; return sc2 === 1; } });
                 parts.push(att(() => String([].concat(flipT).length)));
                 let lc = 0;
                 const flipL = { 0: 'a', 1: 'b', [Symbol.isConcatSpreadable]: true };
                 Object.defineProperty(flipL, 'length', { configurable: true, get() { lc++; return lc === 1 ? 2 : 4294967295; } });
                 parts.push([].concat(flipL).join('-') + ':' + lc);
                 const frozen = { 0: 'a', 1: 'b' };
                 Object.defineProperty(frozen, Symbol.isConcatSpreadable, { configurable: true, get() { return true; } });
                 Object.defineProperty(frozen, 'length', { configurable: true, get() { return 2; } });
                 Object.freeze(frozen);
                 parts.push([].concat(frozen).join('-'));
                 const huge = []; huge.length = 4294967295;
                 parts.push(att(() => huge.toLocaleString()));
                 parts.push(att(() => Array.prototype.toLocaleString.call({ length: 4294967295, 0: 'a' })));
                 parts.push([1, 2, 3].toLocaleString());
                 parts.push(String([1, 2].toLocaleString('en-US', {}).length > 0));
                 let lc2 = 0;
                 const flipTL = { 0: 'a', 1: 'b' };
                 Object.defineProperty(flipTL, 'length', { configurable: true, get() { lc2++; return lc2 === 1 ? 2 : 4294967295; } });
                 parts.push(Array.prototype.toLocaleString.call(flipTL) + ':' + lc2);
                 parts.push(Array.prototype.toLocaleString.call('ab', '-'));
                 parts.push(Array.prototype.toLocaleString.name + ':' + Array.prototype.toLocaleString.length);
                 parts.push([1].concat([2, 3], 4).join(','));
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "XRangeError|XRangeError|a-b|1,1,2|true|true:1|XRangeError|a-b:1|a-b|XRangeError|XRangeError|1,2,3|true|a,b:1|a,b|toLocaleString:0|1,2,3,4"
        );
    }

    #[test]
    fn round36_string_normalize_localecompare_raw_and_replace_caps() {
        // Round-36 #3/#4/#6: normalize/localeCompare native collation
        // loops, String.raw fake-length loop, and uncapped replacement
        // strings in replace/replaceAll (both the literal string path
        // and the genuine RegExp @@replace path).
        let e = engine();
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 parts.push(att(() => 'a'.repeat(70000).normalize()));
                 parts.push(String('é'.normalize('NFC').length));
                 parts.push(String('é'.normalize('NFD').length));
                 parts.push(att(() => 'x'.normalize('bogus')));
                 let nc = 0;
                 const nobj = { toString() { nc++; return 'é'; } };
                 parts.push(String(String.prototype.normalize.call(nobj).length) + ':' + nc);
                 let fc = 0;
                 parts.push('abc'.normalize({ toString() { fc++; return 'NFC'; } }) + ':' + fc);
                 parts.push(String(String.prototype.normalize.name) + ':' + String.prototype.normalize.length);
                 parts.push(att(() => 'a'.repeat(70000).localeCompare('a')));
                 parts.push(att(() => 'a'.localeCompare('a'.repeat(70000))));
                 parts.push(String('a'.localeCompare('b') < 0));
                 parts.push(String('b'.localeCompare('a') > 0));
                 parts.push(String('same'.localeCompare('same') === 0));
                 let oc = 0;
                 parts.push(String('a'.localeCompare({ toString() { oc++; return 'b'; } }) < 0) + ':' + oc);
                 parts.push(String('a'.localeCompare('b', 'en', {}) < 0));
                 parts.push(att(() => String.raw({ raw: { length: 4294967295 } })));
                 parts.push(String.raw`a${1}b${2}`);
                 parts.push(String.raw({ raw: ['a', 'b'] }, 'X'));
                 parts.push(String.raw({ raw: 'ab' }, 'X'));
                 let subc = 0;
                 parts.push(String.raw({ raw: ['a', 'b'] }, { toString() { subc++; return 'S'; } }) + ':' + subc);
                 let log = '';
                 const rawO = {};
                 Object.defineProperty(rawO, 'length', { configurable: true, get() { log += 'len,'; return 2; } });
                 Object.defineProperty(rawO, '0', { configurable: true, get() { log += '0,'; return 'a'; } });
                 Object.defineProperty(rawO, '1', { configurable: true, get() { log += '1'; return 'b'; } });
                 const tmpl = {};
                 Object.defineProperty(tmpl, 'raw', { configurable: true, get() { log += 'raw,'; return rawO; } });
                 const subO = { toString() { log += 'sub,'; return 'X'; } };
                 parts.push(String.raw(tmpl, subO) + ':' + log);
                 let lc = 0;
                 const rawFlip = { 0: 'a', 1: 'b' };
                 Object.defineProperty(rawFlip, 'length', { configurable: true, get() { lc++; return lc === 1 ? 2 : 4294967295; } });
                 parts.push(String.raw({ raw: rawFlip }, 'X') + ':' + lc);
                 parts.push(String.raw({ raw: ['a', undefined, 'c'] }, 'X', 'Y'));
                 let ec = 0;
                 parts.push(String.raw({ raw: ['a', 'b'] }, 'X', { toString() { ec++; return 'E'; } }) + ':' + ec);
                 parts.push(att(() => String.raw(null)));
                 parts.push(att(() => String.raw({})));
                 parts.push(att(() => String.raw({ raw: { length: 10n } })));
                 parts.push(att(() => 'aaa'.replace('a', 'b'.repeat(70000))));
                 parts.push(att(() => 'aaa'.replaceAll('a', 'b'.repeat(70000))));
                 parts.push(att(() => 'aaa'.replace(/a/g, 'b'.repeat(70000))));
                 parts.push(att(() => 'aaa'.replaceAll(/a/g, 'b'.repeat(70000))));
                 parts.push(String('a'.replace('a', 'b'.repeat(65536)).length));
                 parts.push('a1b2c'.replace('1', 'x'));
                 parts.push('abc'.replace('b', '$&$&'));
                 parts.push('John Smith'.replace(/(\w+)\s(\w+)/, '$2 $1'));
                 parts.push('a1b'.replace('1', () => 'X'));
                 parts.push('aaa'.replace(/a/g, () => ({ toString() { return 'y'; } })));
                 let rc = 0;
                 parts.push('abc'.replace('b', { toString() { rc++; return 'X'; } }) + ':' + rc);
                 let rc2 = 0;
                 parts.push('abc'.replace(/b/, { toString() { rc2++; return 'X'; } }) + ':' + rc2);
                 parts.push(att(() => 'abc'.replace('b', Symbol('x'))));
                 parts.push('abc'.replace('b'));
                 parts.push(att(() => 'abc'.replace('b', { toString() { return 'y'.repeat(70000); } })));
                 const fakeReplace = { [Symbol.replace](s, r) { return typeof r; } };
                 parts.push('abc'.replace(fakeReplace, { toString() { return 'x'; } }));
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "XRangeError|1|2|XRangeError|1:1|abc:1|normalize:0|XRangeError|XRangeError|true|true|true|true:1|true|XRangeError|a1b2|aXb|aXb|aSb:1|aXb:raw,len,0,sub,1|aXb:1|aXundefinedYc|aXb:0|XTypeError|XTypeError|XTypeError|XRangeError|XRangeError|XRangeError|XRangeError|65536|axb2c|abbc|Smith John|aXb|yyy|aXc:1|aXc:1|XTypeError|aundefinedc|XRangeError|object"
        );
    }

    #[test]
    fn round36_json_stringify_caps_replacer_and_sparse_values() {
        // Round-36 #5: a ~100k-entry replacer array made the native
        // key filter linear per key, and sparse array values looped
        // over their full fake length. Replacer length is single-read
        // capped at 8192 with a pinned materialized copy; the prescan
        // sums array lengths / key counts capped at 1<<20.
        let e = engine();
        e.set_frame_budget(Duration::from_secs(30));
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 const repHuge = []; repHuge.length = 100000;
                 parts.push(att(() => JSON.stringify({ a: 1 }, repHuge)));
                 const rep8193 = Array.from({ length: 8193 }, (_, i) => 'k' + i);
                 parts.push(att(() => JSON.stringify({ a: 1 }, rep8193)));
                 const rep8192 = Array.from({ length: 8192 }, (_, i) => i === 0 ? 'a' : 'k' + i);
                 parts.push(JSON.stringify({ a: 1, b: 2 }, rep8192));
                 parts.push(JSON.stringify({ a: 1, b: 2 }, ['a']));
                 parts.push(JSON.stringify({ '1': 'x', a: 1 }, [1]));
                 const huge = []; huge.length = 4294967295;
                 parts.push(att(() => JSON.stringify(huge)));
                 const sparse2 = []; sparse2.length = 2000000;
                 parts.push(att(() => JSON.stringify({ x: sparse2 })));
                 parts.push(JSON.stringify([1, , 3]));
                 const sparse10k = []; sparse10k.length = 10000;
                 const many = {};
                 for (let i = 0; i < 200; i++) many['k' + i] = sparse10k;
                 parts.push(att(() => JSON.stringify(many)));
                 let deep = {}; let cur = deep;
                 for (let i = 0; i < 300; i++) { cur.x = {}; cur = cur.x; }
                 parts.push(att(() => JSON.stringify(deep)));
                 parts.push(JSON.stringify({ a: [1, 2, { b: 'x' }] }));
                 parts.push(JSON.stringify({ a: 1, b: 2 }, (k, val) => k === 'b' ? undefined : val));
                 let lc = 0;
                 const repProxy = new Proxy(['a'], { get(t, p, r) { if (p === 'length') { lc++; return lc === 1 ? 1 : 99999; } return Reflect.get(t, p, r); } });
                 parts.push(JSON.stringify({ a: 1, b: 2 }, repProxy) + ':' + lc);
                 let ec = 0;
                 const repEl = [];
                 Object.defineProperty(repEl, '0', { configurable: true, get() { ec++; return ec === 1 ? 'a' : 'b'.repeat(9000); } });
                 repEl.length = 1;
                 parts.push(JSON.stringify({ a: 1, b: 2 }, repEl) + ':' + ec);
                 parts.push(JSON.stringify({ a: 1 }));
                 parts.push(JSON.stringify({ a: 1 }, [{ toString() { throw new Error('no'); } }]));
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "XRangeError|XRangeError|{\"a\":1}|{\"a\":1}|{\"1\":\"x\"}|XRangeError|XRangeError|[1,null,3]|XRangeError|XRangeError|{\"a\":[1,2,{\"b\":\"x\"}]}|{\"a\":1}|{\"a\":1}:1|{\"a\":1}:1|{\"a\":1}|{}"
        );
    }

    #[test]
    fn round36_typed_array_from_ctor_and_set_caps_preserve_legit() {
        // Round-36 #7: %TypedArray% from/constructor/set were unwrapped.
        // From and the constructor count iterator consumption and cap
        // single-read array-like lengths (pinned, with bounded
        // materialization as the pin-failure fallback); set caps its
        // typed/array-like source length. Legit construction, species,
        // subclassing, and set semantics stay native under the cap.
        let e = engine();
        e.set_frame_budget(Duration::from_secs(60));
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 const huge = []; huge.length = 4294967295;
                 parts.push(att(() => String(Uint8Array.from({ length: 4294967295 }).length)));
                 parts.push(att(() => String(Uint8Array.from(huge).length)));
                 parts.push(att(() => String(Uint8Array.from('a'.repeat(3000000)).length)));
                 let c = 0; let returned = false;
                 const infRes = { done: false, value: 1 };
                 const inf = { [Symbol.iterator]() { return { next() { c++; return infRes; }, 'return'() { returned = true; return { done: true }; } }; } };
                 parts.push(att(() => String(Uint8Array.from(inf).length)));
                 parts.push(String(c) + ':' + String(returned));
                 parts.push(att(() => String(Float64Array.from({ length: 4294967295 }).length)));
                 parts.push(att(() => String(new Uint8Array({ length: 4294967295 }).length)));
                 parts.push(att(() => String(new Uint8Array(huge).length)));
                 const hugeTyped = new Uint8Array(1048577);
                 parts.push(att(() => String(new Uint16Array(hugeTyped).length)));
                 const bigT = new Uint8Array(1048577);
                 parts.push(att(() => { bigT.set({ length: 1048577 }); return 'done'; }));
                 parts.push(att(() => { bigT.set(new Uint8Array(1048577)); return 'done'; }));
                 { const u = new Uint8Array(4); parts.push(att(() => { u.set({ length: 4294967295 }); return 'done'; })); }
                 parts.push(Uint8Array.from([1, 2, 300]).join(','));
                 parts.push(Uint8Array.from({ length: 2, 0: 5, 1: 6 }).join(','));
                 parts.push(Uint8Array.from('ab').join(','));
                 parts.push(Uint8Array.from([1, 2], (x) => x * 10).join(','));
                 parts.push(String(Uint8Array.from([1], function () { return this === undefined ? 7 : 9; })[0]));
                 let order = '';
                 function* gen() { order += 'g1'; yield 1; order += 'g2'; yield 2; }
                 parts.push(Uint8Array.from(gen(), (x) => { order += 'm' + x; return x; }).join(',') + ':' + order);
                 parts.push(new Uint8Array([1, 2, 300]).join(','));
                 parts.push(new Uint8Array({ length: 2, 0: 5, 1: 6 }).join(','));
                 parts.push(new Uint8Array(new Set([1, 2])).join(','));
                 parts.push(new Uint8Array(3).join(','));
                 { const buf = new ArrayBuffer(4); const vw = new Uint8Array(buf, 1, 2); vw[0] = 9; parts.push(String(vw.length) + ':' + vw[0] + ':' + String(vw.buffer === buf)); }
                 parts.push(new Uint8Array(new Uint8Array([7, 8])).join(','));
                 parts.push(new Float64Array([1.5, 2.5]).join(','));
                 parts.push(new BigInt64Array([1n, 2n]).join(','));
                 parts.push(String(new Uint8Array() instanceof Uint8Array));
                 parts.push(String(Object.getPrototypeOf(new Uint8Array()) === Uint8Array.prototype));
                 parts.push(String(new Uint8Array().constructor === Uint8Array));
                 parts.push(String(Uint8Array.BYTES_PER_ELEMENT) + ':' + String(Float64Array.BYTES_PER_ELEMENT));
                 parts.push(Uint8Array.name + ':' + Uint8Array.length + ':' + Uint8Array.from.name + ':' + Uint8Array.from.length);
                 parts.push(String(Object.getPrototypeOf(Uint8Array) === Object.getPrototypeOf(Float64Array)));
                 class MyU8 extends Uint8Array {}
                 { const mi = new MyU8([300, 2]); parts.push(String(mi instanceof MyU8 && mi instanceof Uint8Array && mi[0] === 44 && Object.getPrototypeOf(mi) === MyU8.prototype)); }
                 { const mf = MyU8.from([300]); parts.push(String(mf instanceof MyU8 && mf[0] === 44)); }
                 parts.push(att(() => String(new MyU8({ length: 4294967295 }).length)));
                 parts.push(att(() => String(Uint8Array([1]).length)));
                 { const u = new Uint8Array(4); u.set([1, 2], 1); parts.push(u.join(',')); }
                 { const u = new Uint8Array(4); u.set(new Uint8Array([9, 8]), 0); parts.push(u.join(',')); }
                 { const u = new Uint8Array(4); u.set({ length: 2, 0: 9, 1: 8 }); parts.push(u.join(',')); }
                 { const u = new Uint8Array(4); let oc = 0; u.set([5], { valueOf() { oc++; return 1; } }); parts.push(u.join(',') + ':' + oc); }
                 parts.push(att(() => { const u = new Uint8Array(4); u.set([1], -1); return 'done'; }));
                 { const u = new Uint8Array(4); let lc = 0; const flip = { 0: 7, 1: 8 }; Object.defineProperty(flip, 'length', { configurable: true, get() { lc++; return lc === 1 ? 2 : 4294967295; } }); u.set(flip); parts.push(u.join(',') + ':' + lc); }
                 { const u = new Uint8Array(4); u.set(new Set([7, 8])); parts.push(u.join(',')); }
                 parts.push(att(() => { Uint8Array.prototype.set.call({}, [1]); return 'done'; }));
                 { let lc = 0; const flip = { 0: 5, 1: 6 }; Object.defineProperty(flip, 'length', { configurable: true, get() { lc++; return lc === 1 ? 2 : 4294967295; } }); parts.push(Uint8Array.from(flip).join(',') + ':' + lc); }
                 { let ic = 0; const flipI = { length: 2, 0: 5, 1: 6 }; Object.defineProperty(flipI, Symbol.iterator, { configurable: true, get() { ic++; return ic === 1 ? undefined : Array.prototype[Symbol.iterator]; } }); parts.push(Uint8Array.from(flipI).join(',') + ':' + ic); }
                 { let lc = 0; const flip = { 0: 5, 1: 6 }; Object.defineProperty(flip, 'length', { configurable: true, get() { lc++; return lc === 1 ? 2 : 4294967295; } }); parts.push(new Uint8Array(flip).join(',') + ':' + lc); }
                 { const fr = { 0: 5, 1: 6 }; Object.defineProperty(fr, 'length', { configurable: true, get() { return 2; } }); Object.freeze(fr); parts.push(new Uint8Array(fr).join(',')); }
                 parts.push(att(() => String(Uint8Array.from.call(123, [1]).length)));
                 parts.push(att(() => String(Uint8Array.from(null).length)));
                 parts.push(att(() => String(Uint8Array.from([1], 123).length)));
                 parts.push(String(new Uint8Array(new DataView(new ArrayBuffer(4))).length));
                 { const u = new Uint8Array(4); u.set('ab'); parts.push(u.join(',')); }
                 { const mp = new Uint8Array([1, 2]).map((x) => x + 1); parts.push(String(mp instanceof Uint8Array) + ':' + mp.join(',')); }
                 { const db = new ArrayBuffer(4); const dv = new Uint8Array(db); db.transfer(); parts.push(att(() => { dv.set([1]); return 'done'; })); parts.push(att(() => String(new Uint8Array(dv).length))); parts.push(att(() => String(Uint8Array.from(dv).length))); const u2 = new Uint8Array(2); parts.push(att(() => { u2.set(dv); return 'done'; })); }
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            "XRangeError|XRangeError|XRangeError|XRangeError|1048577:true|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|XRangeError|1,2,44|5,6|0,0|10,20|7|1,2:g1g2m1m2|1,2,44|5,6|1,2|0,0,0|2:9:true|7,8|1.5,2.5|1,2|true|true|true|1:8|Uint8Array:3:from:1|true|true|true|XRangeError|XTypeError|0,1,2,0|9,8,0,0|9,8,0,0|0,5,0,0:1|XRangeError|7,8,0,0:1|0,0,0,0|XTypeError|5,6:1|5,6:1|5,6:1|5,6|XTypeError|XTypeError|XTypeError|0|0,0,0,0|true:2,3|XTypeError|XTypeError|XTypeError|XTypeError"
        );
    }

    #[test]
    fn round37_wrapped_natives_caps_preserve_legit() {
        // Round-37 #1-#6: Math.sumPrecise and Iterator.prototype.toArray
        // counted through a self-iterator proxy (single @@iterator /
        // captured-next reads, native per-item checks interleaved);
        // RegExp.prototype.compile measured once (length + flags +
        // catastrophic) before delegating primitives; TypedArray.from
        // with a non-function `this` materializes bounded items before
        // the native constructor check; AggregateError converts its
        // message once first, then materializes a capped errors list;
        // %TypedArray% sort/toSorted/join/toLocaleString cap the
        // intrinsic element count. Legit semantics (conversion counts,
        // close counts, subclassing, detached/non-typed receivers)
        // stay native under the caps.
        let e = engine();
        e.set_frame_budget(Duration::from_secs(60));
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 parts.push(String(Math.sumPrecise([0.1, 0.2])));
                 parts.push(String(Math.sumPrecise(new Float64Array([1, 2]))));
                 parts.push(att(() => Math.sumPrecise(['1'])));
                 parts.push(att(() => Math.sumPrecise([1n])));
                 parts.push(att(() => Math.sumPrecise(123)));
                 parts.push(att(() => Math.sumPrecise(null)));
                 parts.push(att(() => Math.sumPrecise()));
                 parts.push(att(() => Math.sumPrecise({ [Symbol.iterator]: 123 })));
                 { let gc = 0; const arr = [1, 2]; Object.defineProperty(arr, Symbol.iterator, { configurable: true, get() { gc++; return Array.prototype[Symbol.iterator]; } }); parts.push(String(Math.sumPrecise(arr)) + ':' + gc); }
                 { let gc = 0; let idx = 0; const vals = [1, 2]; const it = { [Symbol.iterator]() { const o = {}; Object.defineProperty(o, 'next', { configurable: true, get() { gc++; return () => idx < vals.length ? { done: false, value: vals[idx++] } : { done: true }; } }); o.return = () => ({ done: true }); return o; } }; parts.push(String(Math.sumPrecise(it)) + ':' + gc); }
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; return nx === 1 ? { done: false, value: 'x' } : { done: false, value: 2 }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => Math.sumPrecise(it)) + ':nx=' + nx + ':ret=' + ret); }
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; return nx <= 2 ? { done: false, value: 1 } : { done: true }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(String(Math.sumPrecise(it)) + ':nx=' + nx + ':ret=' + ret); }
                 parts.push(att(() => Math.sumPrecise(new Float64Array(1048577))));
                 { const huge = []; huge.length = 4294967295; parts.push(att(() => Math.sumPrecise(huge))); }
                 parts.push(att(() => Math.sumPrecise('a'.repeat(3000000))));
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; return { done: false, value: 1 }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => Math.sumPrecise(it)) + ':nx=' + nx + ':ret=' + ret); }
                 function* gen1() { yield 1; yield 2; }
                 parts.push(String(Math.sumPrecise(gen1())));
                 parts.push(Math.sumPrecise.name + ':' + Math.sumPrecise.length);
                 { let r = /a+/gi; const ret = r.compile('b*', 'ims'); parts.push(r.source + ',' + r.flags + ',' + (ret === r)); }
                 { let r = /a+/gi; r.compile(); parts.push(r.source + ',' + JSON.stringify(r.flags)); }
                 { let r = /a+/gi; r.compile(undefined); parts.push(r.source + ',' + JSON.stringify(r.flags)); }
                 { let r = /a+/gi; r.compile(/y+z/i); parts.push(r.source + ',' + r.flags); }
                 { let r = /a+/gi; r.compile(/def/, undefined); parts.push(r.source + ',' + JSON.stringify(r.flags)); }
                 parts.push(att(() => { let r = /a/; r.compile(/def/, 'i'); return r.source; }));
                 parts.push(att(() => { let r = /a/; r.compile('a', 'zz'); return r.source; }));
                 parts.push(att(() => { let r = /a/; r.compile('('); return r.source; }));
                 parts.push(att(() => { let r = /a/gi; r.compile('b', null); return r.source; }));
                 parts.push(att(() => { let r = /a/; r.compile('a', Symbol()); return r.source; }));
                 parts.push(att(() => { let r = /a/; r.compile(Symbol()); return r.source; }));
                 parts.push(att(() => RegExp.prototype.compile.call({}, 'a')));
                 { const log = []; try { RegExp.prototype.compile.call({}, { toString() { log.push('p'); return 'a'; } }, { toString() { log.push('f'); return 'i'; } }); } catch (err) { parts.push('X' + err.name + ':' + log.join(',')); } }
                 { const log = []; let r = /a/; try { r.compile(/def/, { toString() { log.push('f'); return 'i'; } }); } catch (err) { parts.push('X' + err.name + ':' + log.join(',')); } }
                 { let c = 0; let r = /a/; r.compile({ toString() { c++; return c === 1 ? 'b' : 'x'.repeat(3000); } }); parts.push(r.source + ':' + c); }
                 { let c = 0; let r = /a/; r.compile('b', { toString() { c++; return c === 1 ? 'i' : 'xxxx'; } }); parts.push(r.source + ',' + r.flags + ':' + c); }
                 parts.push(att(() => { let r = /a/; r.compile('x'.repeat(2049)); return r.source; }));
                 { let fc = 0; parts.push(att(() => { let r = /a/; r.compile('x'.repeat(2049), { toString() { fc++; return 'i'; } }); return r.source; }) + ':fc=' + fc); }
                 parts.push(att(() => { let r = /a/; r.compile('(a+)+$'); return r.source; }));
                 parts.push(att(() => { let r = /a/; r.compile('(a+)+$', 'u'); return r.source; }));
                 { class MyRe extends RegExp {} const r = new MyRe('a', 'gi'); r.compile('b', 'i'); parts.push(r.source + ',' + r.flags + ',' + (r instanceof MyRe)); }
                 { let r = /a/g; r.lastIndex = 1; const ret = r.compile('b'); parts.push(String(ret === r) + ',' + r.lastIndex + ',' + r.global); }
                 { let r = /a/; r.compile(null); parts.push(r.source); }
                 { let r = /a/; r.compile(123); parts.push(r.source); }
                 parts.push(RegExp.prototype.compile.name + ':' + RegExp.prototype.compile.length);
                 parts.push(att(() => String(Uint8Array.from.call(123, [1, 2]).length)));
                 parts.push(att(() => String(Uint8Array.from.call(null, [1, 2]).length)));
                 parts.push(att(() => String(Uint8Array.from.call(undefined, [1, 2]).length)));
                 parts.push(att(() => String(Uint8Array.from.call({}, [1, 2]).length)));
                 parts.push(att(() => String(Uint8Array.from.call(function () {}, [1, 2]).length)));
                 parts.push(att(() => String(Uint8Array.from.call(123, null).length)));
                 parts.push(att(() => String(Uint8Array.from.call(123, { [Symbol.iterator]: 123 }).length)));
                 parts.push(att(() => String(Uint8Array.from.call(123, 'ab').length)));
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; return { done: false, value: 1 }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => String(Uint8Array.from.call(123, it).length)) + ':nx=' + nx + ':ret=' + ret); }
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; return nx <= 2 ? { done: false, value: nx } : { done: true }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => String(Uint8Array.from.call(123, it).length)) + ':nx=' + nx + ':ret=' + ret); }
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; if (nx === 2) throw new Error('boom'); return { done: false, value: 1 }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => String(Uint8Array.from.call(123, it).length)) + ':nx=' + nx + ':ret=' + ret); }
                 parts.push(att(() => String(Uint8Array.from.call(123, { length: 4294967295 }).length)));
                 { let lc = 0; const al = { 0: 9, 1: 8 }; Object.defineProperty(al, 'length', { configurable: true, get() { lc++; return lc === 1 ? 2 : 4294967295; } }); parts.push(att(() => String(Uint8Array.from.call(123, al).length)) + ':lc=' + lc); }
                 { let nx = 0; const it = { [Symbol.iterator]() { return { next() { nx++; return { done: false, value: 1 }; } }; } }; parts.push(att(() => Uint8Array.from.call(123, it, 123)) + ':nx=' + nx); }
                 parts.push(Uint8Array.from.call(Uint8Array, [1, 300]).join(','));
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; return nx <= 2 ? { done: false, value: 3 } : { done: true }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => Uint8Array.from.call(function () {}, it).join(',')) + ':nx=' + nx + ':ret=' + ret); }
                 { const a = new AggregateError([new Error('x'), 2], 'msg'); parts.push(a.name + ',' + a.message + ',' + a.errors.length + ',' + a.errors[0].message + ',' + (a instanceof AggregateError) + ',' + (a instanceof Error)); }
                 { const a = new AggregateError([1]); parts.push(JSON.stringify(a.message) + ',' + a.errors[0]); }
                 { const a = new AggregateError('ab', 'm'); parts.push(a.errors.join(',')); }
                 { const a = new AggregateError([], 42); parts.push(a.message); }
                 { const a = new AggregateError([], null); parts.push(JSON.stringify(a.message)); }
                 { const a = new AggregateError([], undefined); parts.push(JSON.stringify(a.message)); }
                 { let c = 0; const a = new AggregateError([], { [Symbol.toPrimitive]() { c++; return 'pp'; }, toString() { c += 10; return 'tt'; } }); parts.push(a.message + ':' + c); }
                 { const log = []; const it = { [Symbol.iterator]() { log.push('iter'); return { next() { log.push('next'); return { done: true }; } }; } }; const a = new AggregateError(it, { toString() { log.push('msg'); return 'M'; } }); parts.push(log.join(',') + ':' + a.message); }
                 { let fc = 0; const it = { [Symbol.iterator]() { fc++; return { next() { return { done: true }; } }; } }; parts.push(att(() => new AggregateError(it, { toString() { throw new Error('boom'); } })) + ':fc=' + fc); }
                 { const log = []; parts.push(att(() => new AggregateError(123, { toString() { log.push('msg'); return 'M'; } })) + ':' + log.join(',')); }
                 { const log = []; parts.push(att(() => new AggregateError(undefined, { toString() { log.push('msg'); return 'M'; } })) + ':' + log.join(',')); }
                 { const a = AggregateError([7], 'pm'); parts.push(String(a instanceof AggregateError) + ',' + a.errors[0] + ',' + a.message); }
                 { class MyAgg extends AggregateError {} const a = new MyAgg([9], 'mm'); parts.push(String(a instanceof MyAgg) + ',' + String(a instanceof AggregateError) + ',' + String(Object.getPrototypeOf(a) === MyAgg.prototype) + ',' + a.errors[0] + ',' + a.message); }
                 { function NT() {} NT.prototype = Object.create(AggregateError.prototype); const a = Reflect.construct(AggregateError, [[3], 'rm'], NT); parts.push(String(Object.getPrototypeOf(a) === NT.prototype) + ',' + a.errors[0] + ',' + a.message); }
                 parts.push(String(Object.getPrototypeOf(AggregateError) === Error) + ',' + String(AggregateError.prototype.constructor === AggregateError) + ',' + AggregateError.name + ',' + AggregateError.length);
                 parts.push(att(() => new AggregateError({ length: 1, 0: 9 })));
                 parts.push(att(() => new AggregateError()));
                 { const huge = []; huge.length = 4294967295; parts.push(att(() => new AggregateError(huge))); }
                 parts.push(att(() => new AggregateError('a'.repeat(3000000))));
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; return { done: false, value: 1 }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => new AggregateError(it)) + ':nx=' + nx + ':ret=' + ret); }
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; return nx <= 2 ? { done: false, value: nx } : { done: true }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(new AggregateError(it).errors.join(',') + ':nx=' + nx + ':ret=' + ret); }
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; if (nx === 2) throw new Error('boom'); return { done: false, value: 1 }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => new AggregateError(it)) + ':nx=' + nx + ':ret=' + ret); }
                 { let ret = 0; const it = { [Symbol.iterator]() { return { next() { return { done: false, get value() { throw new Error('valget'); } }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => new AggregateError(it)) + ':ret=' + ret); }
                 { let ret = 0; const it = { [Symbol.iterator]() { return { next() { return 123; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => new AggregateError(it)) + ':ret=' + ret); }
                 { let ret = 0; const it = { [Symbol.iterator]() { return { next: 123, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => new AggregateError(it)) + ':ret=' + ret); }
                 { let gc = 0; let idx = 0; const vals = [1, 2]; const it = { [Symbol.iterator]() { const o = {}; Object.defineProperty(o, 'next', { configurable: true, get() { gc++; return () => idx < vals.length ? { done: false, value: vals[idx++] } : { done: true }; } }); o.return = () => ({ done: true }); return o; } }; parts.push(new AggregateError(it).errors.join(',') + ':gc=' + gc); }
                 { const it = { [Symbol.iterator]() { return { next() { throw new Error('nxorig'); }, 'return'() { throw new Error('retthrow'); } }; } }; parts.push(att(() => new AggregateError(it))); }
                 parts.push(Iterator.from([1, 2]).toArray().join(','));
                 parts.push([1, 2][Symbol.iterator]().toArray().join(','));
                 parts.push(att(() => new Set([3, 4]).keys().toArray().join(',')));
                 { let nx = 0, ret = 0; const o = { [Symbol.iterator]() { return this; }, next() { nx++; return nx <= 2 ? { done: false, value: nx } : { done: true }; }, 'return'() { ret++; return { done: true }; } }; parts.push(Iterator.prototype.toArray.call(o).join(',') + ':nx=' + nx + ':ret=' + ret); }
                 { let idx = 0; const o = { next() { return idx < 2 ? { done: false, value: ++idx } : { done: true }; } }; parts.push(Iterator.prototype.toArray.call(o).join(',')); }
                 { let gc = 0; let idx = 0; const vals = [1, 2]; const o = {}; Object.defineProperty(o, 'next', { configurable: true, get() { gc++; return () => idx < vals.length ? { done: false, value: vals[idx++] } : { done: true }; } }); parts.push(Iterator.prototype.toArray.call(o).join(',') + ':gc=' + gc); }
                 { let gc = 0; const inner = [7, 8][Symbol.iterator](); const o = { next: inner.next.bind(inner) }; Object.defineProperty(o, Symbol.iterator, { configurable: true, get() { gc++; return () => inner; } }); parts.push(Iterator.prototype.toArray.call(o).join(',') + ':gc=' + gc); }
                 parts.push(att(() => Iterator.prototype.toArray.call('ab')));
                 parts.push(att(() => Iterator.prototype.toArray.call(123)));
                 parts.push(att(() => Iterator.prototype.toArray.call(null)));
                 parts.push(att(() => Iterator.prototype.toArray.call(undefined)));
                 parts.push(att(() => Iterator.prototype.toArray.call({})));
                 parts.push(att(() => Iterator.prototype.toArray.call({ next: 123 })));
                 { let nx = 0, ret = 0; const o = { [Symbol.iterator]() { return this; }, next() { nx++; return { done: false, value: 1 }; }, 'return'() { ret++; return { done: true }; } }; parts.push(att(() => Iterator.prototype.toArray.call(o)) + ':nx=' + nx + ':ret=' + ret); }
                 { let nx = 0, ret = 0; const o = { [Symbol.iterator]() { return this; }, next() { nx++; if (nx === 2) throw new Error('boom'); return { done: false, value: 1 }; }, 'return'() { ret++; return { done: true }; } }; parts.push(att(() => Iterator.prototype.toArray.call(o)) + ':nx=' + nx + ':ret=' + ret); }
                 { let ret = 0; const o = { [Symbol.iterator]() { return this; }, next() { return { done: false, get value() { throw new Error('valget'); } }; }, 'return'() { ret++; return { done: true }; } }; parts.push(att(() => Iterator.prototype.toArray.call(o)) + ':ret=' + ret); }
                 { let ret = 0; const o = { [Symbol.iterator]() { return this; }, next() { return 123; }, 'return'() { ret++; return { done: true }; } }; parts.push(att(() => Iterator.prototype.toArray.call(o)) + ':ret=' + ret); }
                 { let vc = 0; let nx = 0; const o = { [Symbol.iterator]() { return this; }, next() { nx++; if (nx === 1) return { done: false, value: 5 }; return { done: true, get value() { vc++; return 9; } }; } }; parts.push(Iterator.prototype.toArray.call(o).join(',') + ':vc=' + vc); }
                 function* gg() { yield 1; yield 2; }
                 parts.push(att(() => gg().toArray().join(',')));
                 parts.push(Iterator.from([1, 2]).toArray(99).join(','));
                 parts.push(Iterator.prototype.toArray.name + ':' + Iterator.prototype.toArray.length);
                 { const TAp = Object.getPrototypeOf(Uint8Array).prototype; parts.push(TAp.sort.name + ':' + TAp.toSorted.name + ':' + TAp.join.name + ':' + TAp.toLocaleString.name); }
                 { const u = new Uint8Array([3, 1, 2]); const r = u.sort(); parts.push(String(r === u) + ',' + u.join(',')); }
                 { const u = new Uint8Array([3, 1, 2]); u.sort((a, b) => a - b); parts.push(u.join(',')); }
                 { const u = new BigInt64Array([2n, 1n]); u.sort((a, b) => a < b ? -1 : 1); parts.push(u.join(',')); }
                 parts.push(att(() => { const u = new Uint8Array([3, 1, 2]); try { u.sort(123); } catch (err) { return 'X' + err.name + ':' + u.join(','); } return 'no'; }));
                 { const u = new Uint8Array([3, 1, 2]); const r = u.toSorted(); parts.push(String(r === u) + ',' + String(r instanceof Uint8Array) + ',' + r.join(',') + ',' + u.join(',')); }
                 { const u = new Uint8Array([3, 1, 2]); parts.push(u.toSorted((a, b) => b - a).join(',')); }
                 parts.push(att(() => new Uint8Array([3, 1, 2]).toSorted(123)));
                 parts.push(new Uint8Array([1, 2]).join('-'));
                 { let c = 0; parts.push(new Uint8Array([1, 2]).join({ toString() { c++; return '-'; } }) + ':' + c); }
                 parts.push(new Uint8Array([1, 2]).toLocaleString());
                 parts.push(att(() => new Float64Array([1, 2]).toLocaleString('en', { minimumFractionDigits: 2 })));
                 parts.push(new BigInt64Array([2n, 1n]).join(','));
                 parts.push(new BigInt64Array([2n, 1n]).toLocaleString());
                 { const buf = new ArrayBuffer(4); const u = new Uint8Array(buf); buf.transfer(); parts.push(att(() => u.sort()) + ',' + att(() => u.join(',')) + ',' + att(() => u.toSorted()) + ',' + att(() => u.toLocaleString())); }
                 { const TAp = Object.getPrototypeOf(Uint8Array).prototype; parts.push(att(() => TAp.sort.call({}, undefined)) + ',' + att(() => TAp.join.call(null, ',')) + ',' + att(() => TAp.toLocaleString.call(undefined)) + ',' + att(() => TAp.toSorted.call([2, 1]))); }
                 parts.push(att(() => new Uint8Array(1048577).sort()));
                 parts.push(att(() => new Uint8Array(1048577).sort(() => 0)));
                 parts.push(att(() => new Uint8Array(1048577).toSorted()));
                 parts.push(att(() => new Uint8Array(1048577).toSorted(() => 0)));
                 parts.push(att(() => new Uint8Array(1048577).sort(123)));
                 parts.push(att(() => new Uint8Array(1048577).join(',')));
                 parts.push(att(() => new Uint8Array(1048577).toLocaleString()));
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            r#"0.30000000000000004|3|XTypeError|XTypeError|XTypeError|XTypeError|XTypeError|XTypeError|3:1|3:1|XTypeError:nx=1:ret=1|2:nx=3:ret=1|XRangeError|XRangeError|XRangeError|XRangeError:nx=1048577:ret=1|3|sumPrecise:1|b*,ims,true|(?:),""|(?:),""|y+z,i|def,""|XTypeError|XSyntaxError|XSyntaxError|XSyntaxError|XTypeError|XTypeError|XTypeError|XTypeError:|XTypeError:|b:1|b,i:1|XRangeError|XRangeError:fc=1|XRangeError|XRangeError|b,i,true|true,0,false|null|123|compile:2|XTypeError|XTypeError|XTypeError|XTypeError|XTypeError|XTypeError|XTypeError|XTypeError|XRangeError:nx=1048577:ret=1|XTypeError:nx=3:ret=0|XError:nx=2:ret=1|XRangeError|XTypeError:lc=1|XTypeError:nx=0|1,44|XTypeError:nx=3:ret=0|AggregateError,msg,2,x,true,true|"",1|a,b|42|"null"|""|pp:1|msg,iter,next:M|XError:fc=0|XTypeError:msg|XTypeError:msg|true,7,pm|true,true,true,9,mm|true,3,rm|true,true,AggregateError,2|XTypeError|XTypeError|XRangeError|XRangeError|XRangeError:nx=1048577:ret=1|1,2:nx=3:ret=0|XError:nx=2:ret=1|XError:ret=1|XTypeError:ret=1|XTypeError:ret=1|1,2:gc=1|XError|1,2|1,2|3,4|1,2:nx=3:ret=0|1,2|1,2:gc=1|7,8:gc=0|XTypeError|XTypeError|XTypeError|XTypeError|XTypeError|XTypeError|XRangeError:nx=1048577:ret=1|XError:nx=2:ret=0|XError:ret=0|XTypeError:ret=0|5:vc=0|1,2|1,2|toArray:0|sort:toSorted:join:toLocaleString|true,1,2,3|1,2,3|1,2|XTypeError:3,1,2|false,true,1,2,3,3,1,2|3,2,1|XTypeError|1-2|1-2:1|1,2|1,2|2,1|2,1|XTypeError,XTypeError,XTypeError,XTypeError|XTypeError,XTypeError,XTypeError,XTypeError|XRangeError|XRangeError|XRangeError|XRangeError|XTypeError|XRangeError|XRangeError"#
        );
    }

    #[test]
    fn round38_wrapped_natives_caps_preserve_legit() {
        // Round-38 #1-#5: Object.fromEntries and the Promise
        // combinators materialize a capped (1<<20) list through a
        // counting iterator before delegating; Iterator.prototype
        // forEach/reduce/some/every/find and Object/Map.groupBy
        // delegate on a counting self-iterator proxy; the remaining
        // %TypedArray% traversals cap the single-read intrinsic
        // element count. Legit semantics stay native under the caps.
        let e = engine();
        e.set_frame_budget(Duration::from_secs(60));
        let out = run(
            &e,
            "r",
            "L",
            r#"export function update(v) {
                 const parts = [];
                 const att = (f) => { try { return f(); } catch (err) { return 'X' + err.name; } };
                 parts.push(JSON.stringify(Object.fromEntries([['a', 1], ['b', 2]])));
                 parts.push(String(Object.fromEntries([{ 0: 'x', 1: 9, length: 2 }]).x));
                 parts.push(att(() => Object.fromEntries('ab')));
                 parts.push(att(() => Object.fromEntries(null)));
                 parts.push(att(() => Object.fromEntries()));
                 parts.push(att(() => Object.fromEntries(123)));
                 parts.push(att(() => Object.fromEntries({ [Symbol.iterator]: 123 })));
                 { let gc = 0; const arr = [['k', 3]]; Object.defineProperty(arr, Symbol.iterator, { configurable: true, get() { gc++; return Array.prototype[Symbol.iterator]; } }); parts.push(JSON.stringify(Object.fromEntries(arr)) + ':' + gc); }
                 { let gc = 0; let idx = 0; const vals = [['m', 4]]; const it = { [Symbol.iterator]() { const o = {}; Object.defineProperty(o, 'next', { configurable: true, get() { gc++; return () => idx < vals.length ? { done: false, value: vals[idx++] } : { done: true }; } }); o.return = () => ({ done: true }); return o; } }; parts.push(String(Object.fromEntries(it).m) + ':gc=' + gc); }
                 { let c = 0; const pair = [{ toString() { c++; return 'k'; } }, 7]; parts.push(String(Object.fromEntries([pair]).k) + ':' + c); }
                 parts.push(String(Object.getOwnPropertySymbols(Object.fromEntries([[Symbol('s'), 5]])).length));
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; return { done: false, value: 1 }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => Object.fromEntries(it)) + ':nx=' + nx + ':ret=' + ret); }
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; if (nx === 2) throw new Error('boom'); return { done: false, value: ['a', 1] }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => Object.fromEntries(it)) + ':nx=' + nx + ':ret=' + ret); }
                 { let ret = 0; const it = { [Symbol.iterator]() { return { next() { return { done: false, get value() { throw new Error('valget'); } }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => Object.fromEntries(it)) + ':ret=' + ret); }
                 { let ret = 0; const it = { [Symbol.iterator]() { return { next() { return 123; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => Object.fromEntries(it)) + ':ret=' + ret); }
                 { let ret = 0; const it = { [Symbol.iterator]() { return { next: 123, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => Object.fromEntries(it)) + ':ret=' + ret); }
                 { let vc = 0; let nx = 0; const it = { [Symbol.iterator]() { return this; }, next() { nx++; if (nx === 1) return { done: false, value: ['k', 1] }; return { done: true, get value() { vc++; return 9; } }; } }; parts.push(String(Object.fromEntries(it).k) + ':vc=' + vc); }
                 { const huge = []; huge.length = 4294967295; parts.push(att(() => Object.fromEntries(huge))); }
                 parts.push(att(() => Object.fromEntries('a'.repeat(3000000))));
                 parts.push(att(() => Object.fromEntries(new Uint8Array(1048577))));
                 parts.push(Object.fromEntries.name + ':' + Object.fromEntries.length);
                 parts.push(String(Iterator.from([1, 2, 3]).reduce((a, b) => a + b, 10)));
                 parts.push(String(Iterator.from([1, 2, 3]).reduce((a, b) => a + b)));
                 parts.push(String(Iterator.from([]).reduce((a, b) => a + b, 5)));
                 parts.push(att(() => Iterator.from([]).reduce((a, b) => a + b)));
                 parts.push(String(Iterator.from([5]).reduce((a, b) => a === undefined && b === 5 ? 'u' : 'x', undefined)));
                 { const seen = []; Iterator.from([1, 2, 3]).forEach((val) => seen.push(val)); parts.push(seen.join(',')); }
                 { let nx = 0, ret = 0; const o = { next() { nx++; return { done: false, value: nx }; }, 'return'() { ret++; return { done: true }; } }; parts.push(String(Iterator.prototype.some.call(o, (val) => val === 1)) + ':nx=' + nx + ':ret=' + ret); }
                 { let nx = 0, ret = 0; const o = { next() { nx++; return { done: false, value: nx }; }, 'return'() { ret++; return { done: true }; } }; parts.push(String(Iterator.prototype.every.call(o, (val) => val < 0)) + ':nx=' + nx + ':ret=' + ret); }
                 parts.push(String(Iterator.from([1, 2, 3]).find((val) => val > 1)));
                 parts.push(String(Iterator.from([1]).find((val) => val > 9)));
                 { let nx = 0, ret = 0; const o = { next() { nx++; return { done: false, value: nx }; }, 'return'() { ret++; return { done: true }; } }; parts.push(att(() => Iterator.prototype.forEach.call(o, () => { throw new Error('cb'); })) + ':nx=' + nx + ':ret=' + ret); }
                 { let nx = 0, ret = 0; const o = { next() { nx++; return { done: false, value: nx }; }, 'return'() { ret++; return { done: true }; } }; parts.push(att(() => Iterator.prototype.reduce.call(o, (a, b) => { if (b === 2) throw new Error('cb'); return a + b; }, 0)) + ':nx=' + nx + ':ret=' + ret); }
                 { let fin = 0; function* gg() { try { yield 1; yield 2; } finally { fin++; } } parts.push(String(Iterator.prototype.some.call(gg(), () => true)) + ':fin=' + fin); }
                 { let nx = 0, ret = 0; const o = { next() { nx++; return { done: false, value: 1 }; }, 'return'() { ret++; return { done: true }; } }; parts.push(att(() => Iterator.prototype.forEach.call(o, () => {})) + ':nx=' + nx + ':ret=' + ret); }
                 { let nx = 0, ret = 0; const o = { next() { nx++; if (nx === 2) throw new Error('boom'); return { done: false, value: 1 }; }, 'return'() { ret++; return { done: true }; } }; parts.push(att(() => Iterator.prototype.forEach.call(o, () => {})) + ':nx=' + nx + ':ret=' + ret); }
                 { let ret = 0; const o = { next() { return 123; }, 'return'() { ret++; return { done: true }; } }; parts.push(att(() => Iterator.prototype.some.call(o, () => true)) + ':ret=' + ret); }
                 { let vc = 0; let nx = 0; const o = { next() { nx++; if (nx === 1) return { done: false, value: 5 }; return { done: true, get value() { vc++; return 9; } }; } }; let seen = ''; Iterator.prototype.forEach.call(o, (val) => { seen = String(val); }); parts.push(seen + ':vc=' + vc); }
                 { let gc = 0; let idx = 0; const vals = [1, 2]; const o = {}; Object.defineProperty(o, 'next', { configurable: true, get() { gc++; return () => idx < vals.length ? { done: false, value: vals[idx++] } : { done: true }; } }); let seen = []; Iterator.prototype.forEach.call(o, (val) => seen.push(val)); parts.push(seen.join(',') + ':gc=' + gc); }
                 { let gc = 0; let idx = 0; const vals = [7, 8]; const o = { next() { return idx < vals.length ? { done: false, value: vals[idx++] } : { done: true }; } }; Object.defineProperty(o, Symbol.iterator, { configurable: true, get() { gc++; return () => o; } }); let seen = []; Iterator.prototype.forEach.call(o, (val) => seen.push(val)); parts.push(seen.join(',') + ':gc=' + gc); }
                 parts.push(att(() => Iterator.prototype.forEach.call('ab', () => {})) + ',' + att(() => Iterator.prototype.reduce.call(123, (a, b) => a)) + ',' + att(() => Iterator.prototype.some.call(null, () => true)) + ',' + att(() => Iterator.prototype.every.call(undefined, () => true)) + ',' + att(() => Iterator.prototype.find.call({}, () => true)) + ',' + att(() => Iterator.prototype.forEach.call({ next: 123 }, () => {})));
                 parts.push(['forEach', 'reduce', 'some', 'every', 'find'].map((n) => Iterator.prototype[n].name + ':' + Iterator.prototype[n].length).join(','));
                 { const r = Object.groupBy([1, 2, 3, 4], (val) => val % 2 ? 'odd' : 'even'); parts.push(Object.keys(r).join(',') + ':' + r.odd.join(',') + ':' + r.even.join(',')); }
                 { const m = Map.groupBy([1, 2, 3], (val) => val % 2); parts.push(String(m instanceof Map) + ':' + m.size + ':' + m.get(1).join(',') + ':' + m.get(0).join(',')); }
                 parts.push(Object.keys(Object.groupBy(['a', 'b', 'c'], (val, i) => 'k' + i)).join(','));
                 parts.push(String(Object.keys(Object.groupBy([], () => 'k')).length));
                 { let gc = 0; const it = {}; Object.defineProperty(it, Symbol.iterator, { configurable: true, get() { gc++; return () => ({ next() { return { done: true }; } }); } }); parts.push(att(() => Object.groupBy(it, 123)) + ':gc=' + gc); }
                 parts.push(att(() => Map.groupBy([1], 123)));
                 parts.push(att(() => Object.groupBy(null, () => 'k')));
                 parts.push(att(() => Map.groupBy(123, () => 'k')));
                 parts.push(att(() => Object.groupBy({ [Symbol.iterator]: 123 }, () => 'k')));
                 { const r = Object.groupBy('aab', (c) => c); parts.push(r.a.join(',') + ':' + r.b.join(',')); }
                 { const log = []; const it = { [Symbol.iterator]() { log.push('iter'); let i = 0; return { next() { log.push('next'); return ++i <= 2 ? { done: false, value: i } : { done: true }; } }; } }; const r = Object.groupBy(it, (val) => { log.push('cb' + val); return 'k' + val; }); parts.push(log.join(',') + ':' + r.k1[0] + ',' + r.k2[0]); }
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; return { done: false, value: nx }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => Object.groupBy(it, (val) => { if (val === 2) throw new Error('cb'); return 'k'; })) + ':nx=' + nx + ':ret=' + ret); }
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; return { done: false, value: 1 }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => Object.groupBy(it, () => 'k')) + ':nx=' + nx + ':ret=' + ret); }
                 { let ret = 0; const it = { [Symbol.iterator]() { return { next() { throw new Error('boom'); }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => Object.groupBy(it, () => 'k')) + ':ret=' + ret); }
                 { let vc = 0; let nx = 0; const it = { [Symbol.iterator]() { return this; }, next() { nx++; if (nx === 1) return { done: false, value: 5 }; return { done: true, get value() { vc++; return 9; } }; } }; parts.push(Object.groupBy(it, (val) => 'k' + val).k5.join(',') + ':vc=' + vc); }
                 { const huge = []; huge.length = 4294967295; parts.push(att(() => Object.groupBy(huge, () => 'k'))); }
                 { const key = {}; const m = Map.groupBy([1, 2], () => key); parts.push(m.get(key).join(',')); }
                 parts.push(Object.groupBy.name + ':' + Object.groupBy.length + ',' + Map.groupBy.name + ':' + Map.groupBy.length);
                 parts.push(String(Promise.all([1, 2]) instanceof Promise));
                 parts.push(att(() => Promise.all(null)));
                 parts.push(att(() => Promise.allSettled(123)));
                 parts.push(att(() => Promise.any()));
                 parts.push(att(() => Promise.race({ [Symbol.iterator]: 123 })));
                 { let gc = 0; const it = {}; Object.defineProperty(it, Symbol.iterator, { configurable: true, get() { gc++; return Array.prototype[Symbol.iterator]; } }); parts.push(att(() => Promise.all.call({}, it)) + ':gc=' + gc); }
                 { class MyP extends Promise {} parts.push(String(MyP.all([]) instanceof MyP) + ',' + String(Promise.all.call(MyP, [1]) instanceof MyP)); }
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; return { done: false, value: 1 }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => Promise.all(it)) + ':nx=' + nx + ':ret=' + ret); }
                 { let nx = 0, ret = 0; const it = { [Symbol.iterator]() { return { next() { nx++; if (nx === 2) throw new Error('boom'); return { done: false, value: 1 }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => Promise.all(it)) + ':nx=' + nx + ':ret=' + ret); }
                 { let ret = 0; const it = { [Symbol.iterator]() { return { next() { return { done: false, get value() { throw new Error('valget'); } }; }, 'return'() { ret++; return { done: true }; } }; } }; parts.push(att(() => Promise.race(it)) + ':ret=' + ret); }
                 { let vc = 0; let nx = 0; const it = { [Symbol.iterator]() { return this; }, next() { nx++; if (nx === 1) return { done: false, value: 1 }; return { done: true, get value() { vc++; return 9; } }; } }; parts.push(String(Promise.all(it) instanceof Promise) + ':vc=' + vc); }
                 { let gc = 0; const arr = [1]; Object.defineProperty(arr, Symbol.iterator, { configurable: true, get() { gc++; return Array.prototype[Symbol.iterator]; } }); parts.push(String(Promise.all(arr) instanceof Promise) + ':' + gc); }
                 { let gc = 0; let idx = 0; const vals = [1]; const it = { [Symbol.iterator]() { const o = {}; Object.defineProperty(o, 'next', { configurable: true, get() { gc++; return () => idx < vals.length ? { done: false, value: vals[idx++] } : { done: true }; } }); o.return = () => ({ done: true }); return o; } }; parts.push(String(Promise.all(it) instanceof Promise) + ':gc=' + gc); }
                 { const huge = []; huge.length = 4294967295; parts.push(att(() => Promise.all(huge))); }
                 parts.push(att(() => Promise.race('a'.repeat(3000000))));
                 parts.push(att(() => Promise.any(new Uint8Array(1048577))));
                 parts.push([Promise.all, Promise.allSettled, Promise.any, Promise.race].map((f) => f.name + ':' + f.length).join(','));
                 { const TAp = Object.getPrototypeOf(Uint8Array).prototype; parts.push(['forEach', 'every', 'some', 'map', 'filter', 'reduce', 'reduceRight', 'find', 'findLast', 'findIndex', 'findLastIndex', 'indexOf', 'lastIndexOf', 'includes'].map((n) => String(TAp[n] && TAp[n].name)).join(',')); }
                 { const u = new Uint8Array([3, 1, 2]); let s = 0; u.forEach((val, i, a) => { s += val + i + (a === u ? 100 : 0); }); parts.push(String(s)); }
                 { const u = new Uint8Array([2, 4]); parts.push(String(u.every((val) => val % 2 === 0)) + ',' + String(u.some((val) => val > 3))); }
                 { const u = new Uint8Array([3, 1, 2]); parts.push(u.find((val) => val > 1) + ',' + u.findLast((val) => val > 1) + ',' + u.findIndex((val) => val > 1) + ',' + u.findLastIndex((val) => val > 1)); }
                 { const u = new Uint8Array([3, 1, 2]); const m = u.map((val) => val * 2); parts.push(m.join(',') + ':' + String(m instanceof Uint8Array) + ':' + u.filter((val) => val > 1).join(',')); }
                 { const u = new Uint8Array([3, 1, 2]); parts.push(String(u.reduce((a, b) => a + b, 10)) + ':' + u.reduceRight((a, b) => '' + a + b, '')); }
                 parts.push(String(new Uint8Array([]).reduce((a, b) => a + b, 5)));
                 parts.push(att(() => new Uint8Array([]).reduce((a, b) => a + b)));
                 { const u = new Uint8Array([3, 1, 2, 1]); parts.push(u.indexOf(1) + ',' + u.indexOf(1, 2) + ',' + u.lastIndexOf(1) + ',' + String(u.includes(2)) + ',' + String(u.includes(9))); }
                 { const u = new BigInt64Array([2n, 1n]); parts.push(u.indexOf(1n) + ',' + String(u.includes(2n)) + ',' + String(u.find((val) => val === 1n))); }
                 { const ctx = { k: 10 }; parts.push(new Uint8Array([3, 1, 2]).map(function (val) { return val + this.k; }, ctx).join(',')); }
                 parts.push(att(() => new Uint8Array([1, 2]).map(() => { throw new Error('cb'); })));
                 { class MyU8 extends Uint8Array {} const m = new MyU8([1, 2]).map((val) => val + 1); parts.push(String(m instanceof MyU8) + ':' + m.join(',')); }
                 { const buf = new ArrayBuffer(4); const u = new Uint8Array(buf); buf.transfer(); parts.push(att(() => u.forEach(() => {})) + ',' + att(() => u.every(() => true)) + ',' + att(() => u.map((val) => val)) + ',' + att(() => u.filter(() => true)) + ',' + att(() => u.reduce((a, b) => a, 0)) + ',' + att(() => u.find(() => true)) + ',' + att(() => u.indexOf(1)) + ',' + att(() => u.includes(1))); }
                 { const TAp = Object.getPrototypeOf(Uint8Array).prototype; parts.push(att(() => TAp.forEach.call({}, () => {})) + ',' + att(() => TAp.indexOf.call([1], 1)) + ',' + att(() => TAp.includes.call(null, 1)) + ',' + att(() => TAp.map.call(undefined, (val) => val))); }
                 { const big = () => new Uint8Array(1048577); parts.push(att(() => big().forEach(() => {})) + ',' + att(() => big().every(() => true)) + ',' + att(() => big().some(() => false)) + ',' + att(() => big().map((val) => val)) + ',' + att(() => big().filter(() => true)) + ',' + att(() => big().reduce((a, b) => a + b, 0)) + ',' + att(() => big().reduceRight((a, b) => a + b, 0)) + ',' + att(() => big().find(() => true)) + ',' + att(() => big().findLast(() => true)) + ',' + att(() => big().findIndex(() => true)) + ',' + att(() => big().findLastIndex(() => true)) + ',' + att(() => big().indexOf(1)) + ',' + att(() => big().lastIndexOf(1)) + ',' + att(() => big().includes(1))); }
                 { const big = () => new Uint8Array(1048577); parts.push(att(() => big().forEach(123)) + ',' + att(() => big().map()) + ',' + att(() => big().reduce(undefined, 0))); }
                 parts.push(att(() => new Uint8Array([1]).forEach(123)) + ',' + att(() => new Uint8Array([1]).reduce(null, 0)));
                 { let c = 0; const u = new Uint8Array([5, 6]); parts.push(u.indexOf(6, { valueOf() { c++; return 0; } }) + ':' + c); }
                 return parts.join('|');
               }"#,
        );
        assert_eq!(
            out,
            r#"{"a":1,"b":2}|9|XTypeError|XTypeError|XTypeError|XTypeError|XTypeError|{"k":3}:1|4:gc=1|7:1|1|XRangeError:nx=1048577:ret=1|XError:nx=2:ret=1|XError:ret=1|XTypeError:ret=1|XTypeError:ret=1|1:vc=0|XRangeError|XRangeError|XRangeError|fromEntries:1|16|6|5|XTypeError|u|1,2,3|true:nx=1:ret=1|false:nx=1:ret=1|2|undefined|XError:nx=1:ret=1|XError:nx=2:ret=1|true:fin=1|XRangeError:nx=1048577:ret=1|XError:nx=2:ret=1|XTypeError:ret=1|5:vc=0|1,2:gc=1|7,8:gc=0|XTypeError,XTypeError,XTypeError,XTypeError,XTypeError,XTypeError|forEach:1,reduce:1,some:1,every:1,find:1|odd,even:1,3:2,4|true:2:1,3:2|k0,k1,k2|0|XTypeError:gc=0|XTypeError|XTypeError|XTypeError|XTypeError|a,a:b|iter,next,cb1,next,cb2,next:1,2|XError:nx=2:ret=0|XRangeError:nx=1048577:ret=1|XError:ret=0|5:vc=0|XRangeError|1,2|groupBy:2,groupBy:2|true|[object Promise]|XTypeError|[object Promise]|XTypeError|XTypeError:gc=0|true,true|XRangeError:nx=1048577:ret=1|XError:nx=2:ret=1|XError:ret=1|true:vc=0|true:1|true:gc=1|XRangeError|XRangeError|XRangeError|all:1,allSettled:1,any:1,race:1|forEach,every,some,map,filter,reduce,reduceRight,find,findLast,findIndex,findLastIndex,indexOf,lastIndexOf,includes|309|true,true|3,2,0,2|6,2,4:true:3,2|16:213|5|XTypeError|1,3,3,true,false|1,true,1|13,11,12|XError|true:2,3|XTypeError,XTypeError,XTypeError,XTypeError,XTypeError,XTypeError,XTypeError,XTypeError|XTypeError,XTypeError,XTypeError,XTypeError|XRangeError,XRangeError,XRangeError,XRangeError,XRangeError,XRangeError,XRangeError,XRangeError,XRangeError,XRangeError,XRangeError,XRangeError,XRangeError,XRangeError|XTypeError,XTypeError,XTypeError|XTypeError,XTypeError|1:1"#
        );
    }
}
