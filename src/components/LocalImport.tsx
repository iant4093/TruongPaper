// "Import from computer…": copies a Wallpaper Engine item folder or a video file into the
// library through `library_import_local`, then selects the new item. The two choices live in a
// small menu so opening it never shifts the page layout.
import React, { useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { FolderInput } from 'lucide-react';
import { open } from '@tauri-apps/plugin-dialog';
import { useAppStore } from '../store/useAppStore';
import { CancelledError } from '../store/feedback';
import type { WallpaperItem } from '../types/ipc';

const VIDEO_FILTER = [{ name: 'Video', extensions: ['mp4', 'webm', 'mov', 'mkv'] }];

/** Busy is shared by every LocalImport instance (the Library shows two at once in its
 *  empty state): one import makes all of them inert, however they were started. */
let sharedBusy = false;
/** Synchronous check-and-set ownership for the shared flag (round-50):
 *  pick() claims by flipping the MODULE flag synchronously (never the
 *  render-lagged busyRef, which a second same-tick click on another
 *  instance still reads as free before the re-render lands), and stamps
 *  itself as owner — a finally clears the flag only when its own flight
 *  still owns it, so a superseded flight can never clear a newer
 *  flight's mark (or vice versa). */
let sharedBusySeq = 0;
let sharedBusyOwner = 0;
const busyListeners = new Set<() => void>();
const setSharedBusy = (value: boolean) => {
  if (sharedBusy === value) return;
  sharedBusy = value;
  // Per-listener guarded notify: one throwing subscriber (a render-phase
  // listener in another instance) must never escape the busy flip —
  // neither starving the remaining listeners nor stranding the shared
  // busy mark / skipping the refocus in pick()'s finally. Snapshot the
  // set so subscribe/unsubscribe during a notification cannot corrupt
  // the walk.
  for (const listener of [...busyListeners]) {
    try { listener(); } catch { /* one bad listener must not block the rest */ }
  }
};
const subscribeBusy = (listener: () => void) => {
  busyListeners.add(listener);
  return () => { busyListeners.delete(listener); };
};
const useSharedBusy = () => useSyncExternalStore(subscribeBusy, () => sharedBusy, () => sharedBusy);

/** Per-leg guarded listener registration (round-48): returns a guarded
 *  remover when this leg lands, null when its add throws — one hostile
 *  addEventListener stub must not abort the remaining registrations
 *  (losing their legs) or the cleanup for the legs that did land. The
 *  remover is itself per-leg guarded so cleanup continues past a
 *  throwing removeEventListener. */
const safeAddListener = (target: EventTarget, type: string, listener: EventListener, options?: boolean | AddEventListenerOptions): (() => void) | null => {
  try {
    target.addEventListener(type, listener, options);
    return () => { try { target.removeEventListener(type, listener, options); } catch { /* per-leg guarded cleanup */ } };
  } catch { return null; }
};

export const LocalImport: React.FC<{
  onStatus?: (message: string | null) => void;
  /** Error channel: when given, failures go here instead of through onStatus. */
  onError?: (message: string) => void;
  /** Called with the imported item after a successful import. */
  onImported?: (item: WallpaperItem) => void;
  label?: string;
}> = ({ onStatus, onError, onImported, label = 'Import from computer…' }) => {
  const importLocalWallpaper = useAppStore((s) => s.importLocalWallpaper);
  const [choosing, setChoosing] = useState(false);
  const busy = useSharedBusy();
  const busyRef = useRef(busy);
  busyRef.current = busy;
  const root = useRef<HTMLSpanElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  // WebKit does not focus a button on mousedown, so pressing a menu item first
  // blurs the previously focused control with relatedTarget null — before the
  // click that picks. Record pointerdowns inside the menu so that blur is
  // treated as internal instead of unmounting the menu under the press.
  const menuPointerDownRef = useRef(false);
  // Press that started on a menu ITEM (vs on the trigger/padding): a
  // drag-off release or a pointercancel after such a press closes the menu.
  const menuItemPressRef = useRef(false);
  const pressedItemRef = useRef<HTMLElement | null>(null);
  // Press origin inside the root for non-item presses (trigger/padding):
  // a drag-off release from those must close the menu too.
  const pressedInsideRef = useRef<HTMLElement | null>(null);
  const pressedPointerIdRef = useRef<number | null>(null);
  const pressTokenRef = useRef(0);
  // Touch/pen drag-off click suppression (round-50): implicit pointer
  // capture retargets the pointerup (and the compatibility click that
  // follows it) to the PRESSED element even when the release lands
  // outside its rect — without this flag the retargeted click would
  // toggle the trigger back open (or re-pick an item) right after the
  // drag-off close. Armed only for touch/pen drag-off closes in
  // pointerUp; consumed by the next trigger click / pick; a guarded
  // 0ms failsafe clears a stale arm whose click never lands.
  const suppressClickAfterDragOffRef = useRef(false);
  // Generation token for the drag-off arm (round-52): every arm
  // increments it, so the choosing effect's mount-time cleanup can
  // tell a STALE arm (token unchanged since mount → consume) from an
  // in-session re-arm (token bumped → survive to suppress the
  // imminent retargeted click).
  const suppressClickAfterDragOffGenRef = useRef(0);
  // Closed-menu trigger press (round-51): a touch/pen press that began on
  // the trigger while the menu was CLOSED has no choosing-effect press
  // tracking, yet implicit pointer capture retargets its drag-off release
  // (and the compat click) to the trigger — the click would OPEN the menu
  // the release just dragged away from. The trigger's pointerdown records
  // the pending press (+ rect snapshot) here; the mount-level pointerup
  // listener below arms the drag-off suppression when the release lands
  // outside that rect, and the trigger onClick consumes the arm.
  const closedTriggerPressRef = useRef<{ pointerId: number | null; left: number; top: number; right: number; bottom: number } | null>(null);
  const clearItemPress = () => {
    menuPointerDownRef.current = false;
    menuItemPressRef.current = false;
    pressedItemRef.current = null;
    pressedInsideRef.current = null;
    pressedPointerIdRef.current = null;
    pressTokenRef.current += 1;
  };
  // Arm the drag-off click suppression for touch/pen only (round-50):
  // a mouse drag-off fires no retargeted click on the pressed element
  // (the click lands on the common ancestor), so suppressing there
  // would swallow the next GENUINE click. Guarded pointerType read +
  // guarded failsafe scheduling (a throwing timer must not escape
  // pointerup before the close/cleanup above has run).
  const armDragOffClickSuppression = (event: Event) => {
    let pointerType: string | null = null;
    try {
      const value: unknown = (event as PointerEvent).pointerType;
      pointerType = typeof value === 'string' ? value : null;
    } catch { pointerType = null; }
    if (pointerType !== 'touch' && pointerType !== 'pen') return;
    // Arm ONLY after the failsafe timer is actually installed (round-51):
    // a throwing setTimeout must leave the suppression DISARMED instead of
    // armed with no failsafe ever clearing it (the next genuine click would
    // be swallowed forever). The arm lands in the finally, gated on a
    // successful install — the 0ms callback cannot run until this task
    // ends, so arming after scheduling still precedes the failsafe firing.
    let timerInstalled = false;
    // This arm's generation: bumped only when the arm actually lands
    // (below), and the failsafe clears only while THIS generation is
    // still current — a stale arm's failsafe must not disarm a newer
    // in-session re-arm.
    const armGen = suppressClickAfterDragOffGenRef.current + 1;
    try {
      window.setTimeout(() => {
        if (suppressClickAfterDragOffGenRef.current === armGen) suppressClickAfterDragOffRef.current = false;
      }, 0);
      timerInstalled = true;
    } catch { timerInstalled = false; } finally {
      if (timerInstalled) {
        suppressClickAfterDragOffGenRef.current = armGen;
        suppressClickAfterDragOffRef.current = true;
      }
    }
  };

  // A cancellation (CancelledError from the store, e.g. a tombstone-suppressed
  // import) must stay silent: extracting only its message destroyed the
  // instanceof identity downstream toast.error relies on, producing a
  // spurious red "Cancelled" toast. Check identity/name BEFORE extracting.
  const isCancelled = (err: unknown): boolean => {
    try { if (err instanceof CancelledError) return true; } catch { /* fall through to the name check */ }
    try { return (err as { name?: unknown } | null)?.name === 'CancelledError'; } catch { return false; }
  };
  // Guarded error text: a throwing `message` getter or throwing
  // toString/String() must never escape the catch (skipping the error
  // report entirely) — try the message, then String(err), then a
  // generic fallback so a toast/status ALWAYS lands.
  const safeErrorText = (err: unknown): string => {
    try {
      if (err instanceof Error) {
        try {
          const message: unknown = err.message;
          // An empty extracted message must not return '': the report
          // would render blank (no toast/status text at all). Whitespace-
          // only text is blank for the same reason — fall through.
          if (typeof message === 'string' && message.trim() !== '') return message;
        } catch { /* fall through to String(err) */ }
      }
    } catch { /* fall through to String(err) */ }
    try {
      const text = String(err);
      if (typeof text === 'string' && text.trim() !== '') return text;
    } catch { /* generic fallback below */ }
    return 'Unknown error';
  };
  // A throwing parent callback must never escape the import flow (it would
  // strand the busy mark / skip the refocus): report guarded.
  const reportError = (message: string) => {
    try { if (onError) onError(message); else onStatus?.(message); } catch { /* parent callback threw: swallowed */ }
  };
  // Away tracking for the import flight: a pointer/wheel/touch/scroll/
  // focus/keyboard-scroll move OUTSIDE this import during the flight ends
  // the settle refocus below — without it, a click on a non-focusable
  // element (focus on <body>, no focusin) let the settle steal focus back
  // to the trigger and scroll it into view after the user moved on.
  const importInFlightRef = useRef(false);
  const importAwayRef = useRef(false);
  // Flight generation: a settle scheduled by flight N must not clear
  // the flight flag (or focus) of a NEWER flight that superseded it
  // before the rAF fired.
  const importFlightGenRef = useRef(0);
  // Held-Escape repeat suppression: the first Escape closes the menu and
  // unregisters its handler, so auto-repeat keydowns would sail through to
  // the DetailsDrawer beneath and close it too. The guard stays armed
  // until the Escape keyUP, swallowing repeats at capture phase meanwhile.
  const suppressEscapeRepeatRef = useRef(false);
  const suppressEscapeTimerRef = useRef<number | null>(null);
  // Escape-guard TIMER GENERATION: a clearTimeout that THROWS on
  // re-arm leaves the PRIOR timer live; its callback must not disarm
  // the NEW guard it knows nothing about. Every arm/clear bumps the
  // generation and each timer callback only clears while its captured
  // generation is still current — a stale prior timer fires as a no-op.
  const suppressEscapeTimerGenRef = useRef(0);
  // Guarded focus for trigger/item sites: a throwing focus() (foreign
  // element/mock) must never escape the handler that called it.
  const safeFocus = (el: HTMLElement | null | undefined) => {
    try { el?.focus(); } catch { /* focus guarded */ }
  };
  const safeBoundingRect = (el: Element): DOMRect | null => {
    // Snapshot numeric fields (round-49): a foreign/hostile rect whose
    // left/right/top/bottom getters throw (or read non-numeric) must
    // degrade to the null-rect path — callers treat null as outside
    // and still clear the press state instead of escaping pointerup
    // mid-handler with the press stranded.
    try {
      const rect = el.getBoundingClientRect();
      if (!rect || typeof rect !== 'object') return null;
      const numField = (key: string): number | null => {
        try {
          const value: unknown = (rect as unknown as Record<string, unknown>)[key];
          return typeof value === 'number' && Number.isFinite(value) ? value : null;
        } catch { return null; }
      };
      const left = numField('left');
      const right = numField('right');
      const top = numField('top');
      const bottom = numField('bottom');
      if (left === null || right === null || top === null || bottom === null) return null;
      return {
        left, right, top, bottom,
        x: numField('x') ?? left,
        y: numField('y') ?? top,
        width: numField('width') ?? right - left,
        height: numField('height') ?? bottom - top,
        toJSON: () => ({ x: left, y: top, width: right - left, height: bottom - top, left, right, top, bottom }),
      } as DOMRect;
    } catch { return null; }
  };
  // Guarded containment: a throwing `contains` (foreign element/mock)
  // reads as NOT contained instead of escaping the handler that asked.
  const safeContains = (rootEl: Node | null | undefined, target: unknown): boolean => {
    try { return !!rootEl && target instanceof Node && rootEl.contains(target); } catch { return false; }
  };
  // Guarded closest: a throwing/absent `closest` reads as no match.
  const safeClosest = <T extends Element>(el: unknown, selector: string): T | null => {
    try { return el instanceof Element ? el.closest<T>(selector) : null; } catch { return null; }
  };
  // Guarded class membership: a throwing/absent `classList` reads false.
  const safeHasClass = (el: unknown, className: string): boolean => {
    try { return el instanceof Element ? !!el.classList?.contains(className) : false; } catch { return false; }
  };
  // Guarded event-field reads: a foreign/synthetic event whose
  // property getters throw (target/relatedTarget/pointerId/type/
  // button/clientX/clientY/key/repeat) must degrade to the fallback
  // instead of escaping the handler that read it. The CALLS are
  // guarded the same way (a throwing preventDefault/stop*).
  const safeRead = <T,>(read: () => T, fallback: T): T => {
    try { return read(); } catch { return fallback; }
  };
  const safeEventTarget = (event: Event): EventTarget | null => safeRead(() => event.target, null);
  const safeRelatedTarget = (event: FocusEvent): EventTarget | null => safeRead(() => event.relatedTarget as EventTarget | null, null);
  const safePointerId = (event: Event): number | null => safeRead(() => {
    const value: unknown = (event as PointerEvent).pointerId;
    return typeof value === 'number' ? value : null;
  }, null);
  const safePointerType = (event: Event): string | null => safeRead(() => {
    const value: unknown = (event as PointerEvent).pointerType;
    return typeof value === 'string' ? value : null;
  }, null);
  const safePointerButton = (event: Event): number | null => safeRead(() => {
    const value: unknown = (event as PointerEvent).button;
    return typeof value === 'number' ? value : null;
  }, null);
  const safeClientX = (event: Event): number | null => safeRead(() => {
    const value: unknown = (event as PointerEvent).clientX;
    return typeof value === 'number' ? value : null;
  }, null);
  const safeClientY = (event: Event): number | null => safeRead(() => {
    const value: unknown = (event as PointerEvent).clientY;
    return typeof value === 'number' ? value : null;
  }, null);
  // Structural (DOM Event or React synthetic event): the method
  // READ itself may throw on a foreign event — both reads are guarded.
  const safePreventDefault = (event: { preventDefault?: unknown }): void => {
    try {
      const fn = event.preventDefault;
      if (typeof fn === 'function') fn.call(event);
    } catch { /* preventDefault guarded */ }
  };
  const safeStopPropagation = (event: Event): void => {
    try { event.stopPropagation(); } catch { /* stopPropagation guarded */ }
  };
  const safeStopImmediatePropagation = (event: Event): void => {
    try { event.stopImmediatePropagation(); } catch { /* stopImmediatePropagation guarded */ }
  };
  // Guarded visibility reads: a throwing `hidden`/`visibilityState`
  // getter reads as not-hidden instead of escaping the listener.
  const documentIsHidden = (): boolean => {
    let hidden = false;
    let visibilityHidden = false;
    try { hidden = document.hidden === true; } catch { hidden = false; }
    try { visibilityHidden = document.visibilityState === 'hidden'; } catch { visibilityHidden = false; }
    return hidden || visibilityHidden;
  };
  const clearSuppressEscapeGuard = () => {
    // Invalidate any live timer callback FIRST: even if the
    // clearTimeout below throws, no pending callback can later act
    // on a guard armed after this clear.
    suppressEscapeTimerGenRef.current += 1;
    suppressEscapeRepeatRef.current = false;
    if (suppressEscapeTimerRef.current !== null) {
      const timer = suppressEscapeTimerRef.current;
      suppressEscapeTimerRef.current = null;
      try { window.clearTimeout(timer); } catch { /* timer clear guarded */ }
    }
  };
  // (Re)arm the held-Escape guard and refresh its failsafe: while the key
  // is physically held, auto-repeats keep arriving and keep pushing the
  // failsafe out, so repeats stay swallowed indefinitely; once repeats
  // stop (keyup missed elsewhere), the failsafe expires 5s after the LAST
  // repeat instead of mid-hold.
  const armSuppressEscapeGuard = () => {
    // Timers guarded, and the arm flag set ONLY after the failsafe timer
    // is actually installed: a throwing setTimeout/clearTimeout must
    // neither escape the keydown handler nor leave the guard armed with
    // no failsafe to ever clear it. On failure the guard stays disarmed
    // (a fresh Escape then passes normally instead of being swallowed
    // forever by a timer-less latch).
    try {
      // Bump the generation BEFORE clearing the prior timer: if that
      // clear throws, the prior timer stays live but its callback sees
      // a stale generation and no-ops instead of killing this new guard.
      const gen = ++suppressEscapeTimerGenRef.current;
      if (suppressEscapeTimerRef.current !== null) {
        const previous = suppressEscapeTimerRef.current;
        suppressEscapeTimerRef.current = null;
        try { window.clearTimeout(previous); } catch { /* clear guarded: generation check covers the survivor */ }
      }
      const timer = window.setTimeout(() => {
        if (suppressEscapeTimerGenRef.current === gen) clearSuppressEscapeGuard();
      }, 5000);
      suppressEscapeTimerRef.current = timer;
      suppressEscapeRepeatRef.current = true;
    } catch {
      // Disarm the new guard too (and invalidate any survivor timer):
      // never leave the guard armed with no live failsafe — and never
      // let a prior timer's callback clear a LATER guard either.
      suppressEscapeTimerGenRef.current += 1;
      suppressEscapeTimerRef.current = null;
      suppressEscapeRepeatRef.current = false;
    }
  };
  useEffect(() => {
    const outside = (event: Event) => !safeContains(root.current, safeEventTarget(event));
    const onAway = (event: Event) => {
      if (importInFlightRef.current && outside(event)) importAwayRef.current = true;
    };
    const onScrollKey = (event: Event) => {
      // Guarded reads: a throwing `key` getter or throwing
      // activeElement/body reads (foreign stub) must not escape this
      // document listener — an unreadable read simply doesn't count.
      try {
        if (!importInFlightRef.current) return;
        const key = (event as KeyboardEvent).key;
        if (key !== 'ArrowLeft' && key !== 'ArrowRight' && key !== 'ArrowUp' && key !== 'ArrowDown'
          && key !== 'PageDown' && key !== 'PageUp' && key !== 'Home' && key !== 'End' && key !== ' ' && key !== 'Spacebar') return;
        // Single document.body snapshot (round-50): both comparisons
        // judge the SAME body read — a body getter returning a fresh
        // element per read must not split the verdict.
        const bodySnapshot: unknown = document.body;
        if (document.activeElement !== bodySnapshot && event.target !== bodySnapshot) return;
        importAwayRef.current = true;
      } catch { /* unreadable scroll-key read: not an away move */ }
    };
    const onEscapeDown = (event: KeyboardEvent) => {
      // Guarded key/repeat reads + guarded swallow calls: a throwing
      // getter/method on a foreign event must not escape this listener.
      const keyValue = safeRead(() => event.key, '');
      if (keyValue !== 'Escape' || !suppressEscapeRepeatRef.current) return;
      // Keyed on repeat state, not the armed flag alone: a FRESH (non-repeat)
      // Escape after a missed keyup is a new press — disarm and let it pass
      // instead of dead-pressing it once. Only auto-repeats of the original
      // held press are swallowed, and each one refreshes the failsafe so a
      // still-held key stays suppressed well past the original 5s bound.
      if (!safeRead(() => event.repeat, false)) { clearSuppressEscapeGuard(); return; }
      safePreventDefault(event);
      safeStopPropagation(event);
      safeStopImmediatePropagation(event);
      armSuppressEscapeGuard();
    };
    const onEscapeUp = (event: KeyboardEvent) => {
      if (safeRead(() => event.key, '') === 'Escape') clearSuppressEscapeGuard();
    };
    // A missed keyup (key released in another app, a native dialog or an
    // iframe swallowed it) must not leave the guard armed forever,
    // swallowing the next FRESH Escape: window blur / page-hide clear it,
    // and the failsafe timeout armed in the choosing effect bounds it
    // even when neither fires.
    // Window blur / page-hide also drops a pending closed-trigger
    // press (round-52): its pointerup may never land, and a stale
    // press must not arm suppression on a later unrelated release.
    const onWindowBlur = () => { clearSuppressEscapeGuard(); closedTriggerPressRef.current = null; };
    const onVisibility = () => { if (documentIsHidden()) { clearSuppressEscapeGuard(); closedTriggerPressRef.current = null; } };
    // Closed-menu trigger drag-off (round-51): consume the pending press
    // recorded at trigger pointerdown. A release OUTSIDE the snapshot rect
    // arms the touch/pen click suppression (consumed by the trigger's
    // retargeted click, which must not open the menu); a release inside
    // clears the pending press so the click opens normally. Document-level
    // capture sees the release whether it lands on the trigger (implicit
    // capture retarget) or on <body> (a plain outside release).
    const onClosedTriggerPressUp = (event: Event) => {
      const pending = closedTriggerPressRef.current;
      if (!pending) return;
      const pid = safePointerId(event);
      if (pending.pointerId !== null && pid !== null && pid !== pending.pointerId) return;
      closedTriggerPressRef.current = null;
      const clientX = safeClientX(event);
      const clientY = safeClientY(event);
      const withinRect = clientX !== null && clientY !== null
        && clientX >= pending.left && clientX <= pending.right
        && clientY >= pending.top && clientY <= pending.bottom;
      if (!withinRect) armDragOffClickSuppression(event);
    };
    const onClosedTriggerPressCancel = (event: Event) => {
      const pending = closedTriggerPressRef.current;
      if (!pending) return;
      const pid = safePointerId(event);
      if (pending.pointerId !== null && pid !== null && pid !== pending.pointerId) return;
      closedTriggerPressRef.current = null;
    };
    // Per-leg guarded registrations (round-48): each add/remove is its
    // own guarded leg, and the cleanup is returned for every leg that
    // landed — a throwing add/remove on one type/target must not abort
    // the rest or skip the trailing Escape-guard clear.
    const disposers: Array<() => void> = [];
    const add = (target: EventTarget, type: string, listener: unknown, options?: boolean): void => {
      try {
        const dispose = safeAddListener(target, type, listener as EventListener, options);
        if (dispose) disposers.push(dispose);
      } catch { /* per-leg guarded (safeAddListener already guards) */ }
    };
    try {
      add(document, 'pointerdown', onAway, true);
      add(document, 'wheel', onAway, true);
      add(document, 'touchmove', onAway, true);
      add(document, 'scroll', onAway, true);
      add(document, 'focusin', onAway, true);
      add(document, 'pointerup', onClosedTriggerPressUp, true);
      add(document, 'pointercancel', onClosedTriggerPressCancel, true);
      add(document, 'keydown', onScrollKey, true);
      add(document, 'keydown', onEscapeDown, true);
      add(document, 'keyup', onEscapeUp, true);
      add(window, 'keyup', onEscapeUp, true);
      add(window, 'blur', onWindowBlur);
      add(document, 'visibilitychange', onVisibility);
    } catch { /* registration best-effort: the cleanup below is still returned */ }
    return () => {
      try {
        for (const dispose of disposers) {
          try { dispose(); } catch { /* per-leg guarded cleanup */ }
        }
      } finally {
        try { clearSuppressEscapeGuard(); } catch { /* trailing clear is best-effort */ }
      }
    };
  }, []);
  // Focus only once the trigger is enabled again (the busy render disables it),
  // and only reclaim focus that is still unsettled on <body> (or was on the
  // trigger when the import started and has not since landed on a real
  // control): an unconditional refocus would steal focus mid-interaction
  // from wherever the user has put it while the import ran. A recorded
  // away move during the flight cancels the reclaim entirely.
  const refocusTrigger = (hadTriggerFocusAtStart = false) => {
    // The flight flag stays SET until the rAF settle check has run (see
    // pick()'s finally): clearing it before the frame would leave the
    // window between settle and frame unrecorded — an away move there
    // (a click landing focus on <body>) would then be stolen back by
    // the deferred refocus. Away listeners consult importInFlightRef,
    // so it clears only here, after the away check, on every path.
    const flightGen = importFlightGenRef.current;
    const settleFlight = () => {
      if (importFlightGenRef.current === flightGen) importInFlightRef.current = false;
    };
    const focus = () => {
      try {
        if (importFlightGenRef.current !== flightGen) return;
        if (importAwayRef.current) return;
        // Guarded reads + focus: a throwing activeElement/body getter or
        // a throwing trigger focus() must be swallowed here (a rAF
        // callback throw escapes as an uncaught error) — the finally
        // still settles the flight flag below on every path.
        let activeEl: Element | null | undefined;
        let bodyEl: Element | null | undefined;
        try {
          activeEl = document.activeElement;
          bodyEl = document.body;
        } catch { return; }
        if (activeEl === bodyEl || (hadTriggerFocusAtStart && activeEl === bodyEl)) {
          try { safeFocus(triggerRef.current); } catch { /* focus guarded */ }
        }
      } catch { /* settle refocus is best-effort */ } finally { settleFlight(); }
    };
    try {
      if (importAwayRef.current) { settleFlight(); return; }
      let activeNow: Element | null | undefined;
      let bodyNow: Element | null | undefined;
      try {
        activeNow = document.activeElement;
        bodyNow = document.body;
      } catch { settleFlight(); return; }
      if (activeNow !== bodyNow && !hadTriggerFocusAtStart) { settleFlight(); return; }
    } catch { settleFlight(); return; }
    // Guarded scheduling: a throwing requestAnimationFrame/setTimeout
    // (foreign stub) falls back to running the guarded settle focus
    // synchronously instead of escaping pick()'s finally with the
    // flight flag never settled.
    try {
      if (typeof requestAnimationFrame === 'function') requestAnimationFrame(focus);
      else window.setTimeout(focus, 0);
    } catch { focus(); }
  };

  useEffect(() => {
    if (!choosing) return;
    // Stale-arm marker for the unmount-close consumption below: an arm
    // already set when this open session mounted is STALE (its retargeted
    // click never landed and its failsafe never fired) — the cleanup
    // consumes it so it cannot swallow a later genuine click/pick. An arm
    // set DURING this session (the drag-off close itself) survives the
    // cleanup to suppress the imminent retargeted click, which consumes
    // it (trigger onClick / pick) or the failsafe clears it.
    const armedAtEffectMount = suppressClickAfterDragOffRef.current;
    // Generation recorded at mount (round-52): the cleanup below
    // consumes the arm only while this token is still current — an
    // in-session re-arm bumps it and survives the cleanup.
    const dragOffGenAtEffectMount = suppressClickAfterDragOffGenRef.current;
    const away = (event: Event) => { if (!safeContains(root.current, safeEventTarget(event))) setChoosing(false); };
    const key = (event: KeyboardEvent) => {
      // Guarded key/repeat reads + swallow calls (see onEscapeDown).
      if (safeRead(() => event.key, '') === 'Escape') {
        safePreventDefault(event);
        safeStopPropagation(event);
        safeStopImmediatePropagation(event);
        // Arm the held guard BEFORE the repeat return: a repeat seen
        // first by THIS handler (the menu opened mid-hold, so the initial
        // press predates both handlers) must still arm the mount-level
        // guard — otherwise the repeats stop here but nothing keeps
        // swallowing them once this menu handler is gone, and the drawer
        // beneath eats the held Escape.
        armSuppressEscapeGuard();
        // Auto-repeat of the held Escape that is closing this menu: swallow
        // it (and keep swallowing via the mount-level guard until keyup)
        // instead of letting repeats reach the drawer beneath.
        if (safeRead(() => event.repeat, false)) return;
        // (Guard armed above; its failsafe is refreshed by every repeat
        // the mount-level handler swallows, so a long hold stays
        // suppressed; a missed keyup still bounds it, and the next FRESH
        // Escape disarms upstream.)
        setChoosing(false);
        safeFocus(triggerRef.current);
      }
    };
    const pointerDown = (event: Event) => {
      const pid = safePointerId(event);
      // Ignore other pointers/buttons: a second finger (or a non-primary
      // mouse button) must not hijack the tracked press. Guarded
      // pointerId/type/button reads: a throwing getter reads as
      // absent (null), never as a hijack/ignore verdict.
      if (pressedPointerIdRef.current !== null && pid !== null && pid !== pressedPointerIdRef.current) return;
      const pointerButton = safePointerButton(event);
      if (safePointerType(event) === 'mouse' && pointerButton !== null && pointerButton !== 0) return;
      const target = safeEventTarget(event);
      // Internal includes the TRIGGER: with focus inside the menu, a trigger
      // press blurts the focused item to null before the click — treating it
      // as internal lets that click toggle the menu closed on the first try
      // instead of closing on blur and reopening on click.
      menuPointerDownRef.current = safeContains(root.current, target);
      const item = safeClosest<HTMLElement>(target, '.menu-popover .menu-item');
      pressedItemRef.current = item;
      // Track the press origin for ALL presses inside the root: an item
      // press uses the item element, a trigger/popover-padding press uses
      // the trigger/popover surface — so a drag-off release closes whenever
      // the press began inside the popover/trigger (the rect check in
      // pointerUp), not only for item-origin presses.
      const insideEl = item && safeContains(root.current, item) ? item
        : safeContains(root.current, target)
          ? ((safeClosest(target, '.menu-popover') ?? triggerRef.current) as HTMLElement | null)
          : null;
      pressedInsideRef.current = insideEl;
      menuItemPressRef.current = !!item;
      pressedPointerIdRef.current = pid;
      pressTokenRef.current += 1;
      // Popover-PADDING press (inside the popover, not on an item, not
      // the trigger): outside-ish. It blurs the focused item to <body>
      // with no item click to follow, stranding the open menu — close
      // now and restore focus to the trigger (the focusOut/pointerUp
      // guards below cover engines where the blur lands instead).
      if (!item && safeHasClass(insideEl, 'menu-popover')) {
        // Cancel the press's default BEFORE restoring focus: Chromium's
        // mousedown default on the non-focusable padding would otherwise
        // drop focus to <body> AFTER this capture-phase focus() (and the
        // clearItemPress() in this branch makes the pointerup restore unreachable).
        safePreventDefault(event);
        clearItemPress();
        setChoosing(false);
        safeFocus(triggerRef.current);
      }
    };
    // Drag-off dismissal focus restore (Escape/click-close parity): hand
    // focus back to the trigger when focus was inside this menu (still on
    // an item/the trigger) or stranded on <body> by the inside-origin
    // press (WKWebView blurs the item on pointerdown). A real outside
    // control holding focus is never stolen from.
    const restoreTriggerFocusIfInside = () => {
      // Guarded activeElement/body reads: a throwing getter (foreign
      // stub) must not escape pointerup/cancel/blur handlers before
      // their close/cleanup already ran.
      let active: Element | null | undefined;
      let body: Element | null | undefined;
      try {
        active = document.activeElement;
        body = document.body;
      } catch { return; }
      try {
        if (active === body || safeContains(root.current, active)) {
          safeFocus(triggerRef.current);
        }
      } catch { /* contains guarded: focus restore is best-effort */ }
    };
    const pointerUp = (event: Event) => {
      const pid = safePointerId(event);
      if (pressedPointerIdRef.current !== null && pid !== null && pid !== pressedPointerIdRef.current) return;
      // Ignore non-primary button releases (a right-button pointerup must
      // not hijack/close the tracked left-button press), like pointerdown.
      // Guarded pointerId/type/button reads (pointerdown parity).
      const pointerButton = safePointerButton(event);
      if (safePointerType(event) === 'mouse' && pointerButton !== null && pointerButton !== 0) return;
      // Drag-off release: pressed on a menu item, released anywhere else
      // (another item, menu padding, outside the popover) — no click will
      // land on the pressed item, so close rather than leave a stale open
      // menu. Implicit pointer capture retargets this pointerup to the
      // pressed item, so also check the release COORDINATES against its
      // rect (capture-phase listener, as registered below).
      const pressedItem = pressedItemRef.current;
      if (menuItemPressRef.current && pressedItem) {
        const target = safeEventTarget(event);
        const releaseItem = safeClosest(target, '.menu-item');
        // Guarded rect + coordinates: a throwing getBoundingClientRect
        // reads as outside (fail-safe close below, which clears the
        // press state incl. menuPointerDownRef); a throwing/absent
        // clientX/Y falls back to the rect-only ruling — neither
        // escapes pointerup.
        const rect = safeBoundingRect(pressedItem);
        const clientX = safeClientX(event);
        const clientY = safeClientY(event);
        const withinRect = rect !== null && clientX !== null && clientY !== null
          ? clientX >= rect.left && clientX <= rect.right && clientY >= rect.top && clientY <= rect.bottom
          : rect !== null;
        if (releaseItem !== pressedItem || !withinRect) {
          // Touch/pen: suppress the capture-retargeted click that
          // follows so it cannot re-pick/reopen (round-50).
          armDragOffClickSuppression(event);
          clearItemPress();
          setChoosing(false);
          restoreTriggerFocusIfInside();
          return;
        }
      }
      // Padding press (inside the popover, not on an item): the press
      // blurred the focused item to <body>, stranding an open menu with
      // no focus inside it (it would capture Escape later). Treat it as
      // outside-ish: close and restore focus to the trigger.
      const pressedInsideEarly = pressedInsideRef.current;
      if (pressedInsideEarly && !menuItemPressRef.current && safeHasClass(pressedInsideEarly, 'menu-popover')) {
        armDragOffClickSuppression(event);
        clearItemPress();
        setChoosing(false);
        safeFocus(triggerRef.current);
        return;
      }
      // Drag-off release for trigger/padding-origin presses too: pressed
      // inside the root (not on an item), released outside the pressed
      // element's rect — no click will land, so close rather than leave
      // a stale open menu.
      const pressedInside = pressedInsideRef.current;
      if (pressedInside && !menuItemPressRef.current) {
        // Guarded rect (item-branch parity): a throw reads as outside,
        // so the close below clears the press state incl.
        // menuPointerDownRef instead of escaping pointerup.
        const rect = safeBoundingRect(pressedInside);
        const clientX = safeClientX(event);
        const clientY = safeClientY(event);
        const withinRect = rect !== null && clientX !== null && clientY !== null
          ? clientX >= rect.left && clientX <= rect.right && clientY >= rect.top && clientY <= rect.bottom
          : rect !== null;
        if (!withinRect) {
          // Touch/pen drag-off (round-50): the capture-retargeted
          // click on the trigger would otherwise REOPEN the menu
          // this release just closed — suppress that one click.
          armDragOffClickSuppression(event);
          clearItemPress();
          setChoosing(false);
          restoreTriggerFocusIfInside();
          return;
        }
      }
      const token = pressTokenRef.current;
      const clearPressState = () => {
        // Cancellable by token: a newer press supersedes this cleanup.
        if (pressTokenRef.current !== token) return;
        menuPointerDownRef.current = false;
        menuItemPressRef.current = false;
        pressedItemRef.current = null;
        pressedInsideRef.current = null;
        pressedPointerIdRef.current = null;
      };
      // Guarded scheduling: a throwing setTimeout (foreign stub) must
      // not strand menuPointerDownRef/press state — clear synchronously
      // (token-checked) instead of escaping pointerup.
      try { window.setTimeout(clearPressState, 0); } catch { clearPressState(); }
    };
    const pointerCancel = (event: Event) => {
      const pid = safePointerId(event);
      // Untracked cancel (no press recorded — e.g. the menu just opened by
      // keyboard and a stray/foreign pointercancel arrives): there is no
      // press to cancel, so it must not close the just-opened menu. A
      // tracked press always leaves a trace (pointer id and/or the pressed
      // item/inside element — engines/test doubles that drop pointerId
      // still record the item), so "untracked" is all of them empty.
      const noTrackedPress = pressedPointerIdRef.current === null
        && pressedItemRef.current === null
        && pressedInsideRef.current === null
        && !menuItemPressRef.current;
      if (noTrackedPress) return;
      if (pressedPointerIdRef.current !== null && pid !== null && pid !== pressedPointerIdRef.current) return;
      clearItemPress();
      setChoosing(false);
      // Escape/click/drag-off parity: the focused item unmounts with the
      // menu, so hand focus back to the trigger when it was inside/stranded.
      restoreTriggerFocusIfInside();
    };
    // Padding mousedown companion to the pointerdown preventDefault above:
    // cancel the compat mousedown default itself so it cannot move focus
    // to <body> after the pointerdown restore (engines/tests that surface
    // mousedown separately from pointerdown).
    const paddingMouseDown = (event: Event) => {
      const target = safeEventTarget(event);
      if (!safeContains(root.current, target)) return;
      if (!safeClosest(target, '.menu-popover') || safeClosest(target, '.menu-item')) return;
      safePreventDefault(event);
    };
    // Release outside the window may never reach the document: window
    // blur / page hide closes and clears the press state. Like Escape/
    // click/drag-off, restore the trigger when focus was inside the menu
    // (or stranded on <body>) — otherwise the focused item unmounts and
    // focus is dropped with no recovery.
    const windowBlur = () => { clearItemPress(); closedTriggerPressRef.current = null; setChoosing(false); restoreTriggerFocusIfInside(); };
    const visibility = () => { if (documentIsHidden()) { clearItemPress(); closedTriggerPressRef.current = null; setChoosing(false); restoreTriggerFocusIfInside(); } };
    const focusOut = (event: FocusEvent) => {
      // Tabbing past the last item (or focus leaving the popover any other way) closes it,
      // so aria-expanded never reports an open menu that focus has already left.
      // A null-relatedTarget blur caused by a pointerdown on a menu item is
      // internal (WebKit menuitem press, see menuPointerDownRef): ignore it so
      // the click still lands and picks instead of unmounting the menu first.
      // A popover-PADDING press is outside-ish, though: it blurs the
      // focused item to <body> with no item click to follow, stranding
      // the open menu — close it and restore focus to the trigger.
      // Guarded relatedTarget read: a throwing getter reads as null
      // (the null-blur semantics below) instead of escaping focusout.
      const relatedTarget = safeRelatedTarget(event);
      if (!relatedTarget && menuPointerDownRef.current) {
        const pressedEl = pressedInsideRef.current;
        if (pressedEl && !menuItemPressRef.current && safeHasClass(pressedEl, 'menu-popover')) {
          clearItemPress();
          setChoosing(false);
          safeFocus(triggerRef.current);
        }
        return;
      }
      if (root.current && !safeContains(root.current, relatedTarget)) {
        clearItemPress();
        setChoosing(false);
      }
    };
    // Focusin-outside dismissal for the stranded-open state: if focus
    // lands anywhere outside the root while the menu is open (e.g. after
    // a padding press dropped it to <body>), close instead of leaving a
    // stale menu that captures Escape later.
    const focusIn = (event: Event) => {
      if (!safeContains(root.current, safeEventTarget(event))) {
        clearItemPress();
        setChoosing(false);
      }
    };
    // Per-leg guarded registrations (round-48, menu-effect twin): each
    // add/remove is its own guarded leg and the cleanup is returned
    // for every leg that landed — a throwing add/remove must not
    // abort the rest or skip the trailing press-state clear.
    const disposers: Array<() => void> = [];
    const add = (target: EventTarget, type: string, listener: unknown, options?: boolean): void => {
      try {
        const dispose = safeAddListener(target, type, listener as EventListener, options);
        if (dispose) disposers.push(dispose);
      } catch { /* per-leg guarded (safeAddListener already guards) */ }
    };
    try {
      add(document, 'pointerdown', away);
      add(document, 'pointerdown', pointerDown, true);
      add(document, 'pointerup', pointerUp, true);
      add(document, 'pointercancel', pointerCancel, true);
      add(document, 'mousedown', paddingMouseDown, true);
      add(document, 'keydown', key, true);
      add(document, 'focusout', focusOut);
      add(document, 'focusin', focusIn);
      add(window, 'blur', windowBlur);
      add(document, 'visibilitychange', visibility);
    } catch { /* registration best-effort: the cleanup below is still returned */ }
    return () => {
      try {
        for (const dispose of disposers) {
          try { dispose(); } catch { /* per-leg guarded cleanup */ }
        }
      } finally {
        try { clearItemPress(); } catch { /* trailing clear is best-effort */ }
        // Item unmount-close consumes a stale arm (see armedAtEffectMount)
        // — only while its generation is unchanged since mount: an arm
        // RE-armed during this session carries a newer token and must
        // survive to suppress the imminent retargeted click (round-52).
        if (armedAtEffectMount && suppressClickAfterDragOffGenRef.current === dragOffGenAtEffectMount) suppressClickAfterDragOffRef.current = false;
      }
    };
  }, [choosing]);

  // Opening by mouse does not focus anything inside the popover in
  // WKWebView (buttons take no click focus): focus the first menu item so
  // Tab/focusin dismissal and keyboard operation work from the menu.
  // Keyboard-open focus intent: ArrowDown on the trigger opens to the first
  // item, ArrowUp to the last (consumed by the mount effect below).
  const menuOpenFocusLastRef = useRef(false);
  useEffect(() => {
    if (!choosing) return;
    // Guarded query + focus: a throwing querySelectorAll/root read or
    // focus() (foreign stub) must not escape the effect; the open-focus
    // intent is consumed in the finally either way so a stale
    // ArrowUp-open never replays on a later open.
    try {
      const items = [...(root.current?.querySelectorAll<HTMLElement>('.menu-popover .menu-item:not(:disabled)') ?? [])];
      const target = (menuOpenFocusLastRef.current ? items[items.length - 1] : items[0])
        ?? root.current?.querySelector<HTMLElement>('.menu-popover .menu-item')
        ?? triggerRef.current;
      safeFocus(target);
    } catch { /* menu-open focus is best-effort */ } finally {
      menuOpenFocusLastRef.current = false;
    }
  }, [choosing]);

  const pick = async (kind: 'folder' | 'video') => {
    // Drag-off click suppression (round-50): a capture-retargeted
    // click landing on a menu item after a touch/pen drag-off must
    // not open the file dialog — consume the arm and stop here.
    if (suppressClickAfterDragOffRef.current) { suppressClickAfterDragOffRef.current = false; return; }
    // Synchronous shared-busy check-and-set (round-50): judge the
    // MODULE flag directly, never the render-lagged busyRef — a
    // second instance's same-tick click (before its re-render lands
    // the busy flip into busyRef) must still see the busy mark this
    // flight is about to claim, and claim ownership synchronously so
    // the finally below clears only THIS flight's mark.
    if (sharedBusy) return;
    const ownFlight = ++sharedBusySeq;
    sharedBusyOwner = ownFlight;
    importFlightGenRef.current += 1;
    importInFlightRef.current = true;
    importAwayRef.current = false;
    setChoosing(false);
    // Shared busy BEFORE the file dialog opens: while the dialog is up the
    // other LocalImport instance must stay inert too, instead of opening a
    // second dialog over it. The finally below clears it on every path
    // (dialog error, cancel, import success/failure) and refocuses.
    // Both the busy flip AND the focus capture sit INSIDE the try: a
    // throwing notify/activeElement read before the try would strand the
    // shared busy mark (already flipped) with no finally to clear it.
    let hadTriggerFocusAtStart = false;
    try {
      setSharedBusy(true);
      try { hadTriggerFocusAtStart = document.activeElement === triggerRef.current; } catch { hadTriggerFocusAtStart = false; }
      let selected: string | string[] | null;
      try {
        selected = kind === 'folder'
          ? await open({ directory: true, multiple: false, title: 'Choose a Wallpaper Engine item folder' })
          : await open({ directory: false, multiple: false, filters: VIDEO_FILTER, title: 'Choose a video' });
      } catch (err) {
        if (!isCancelled(err)) reportError(safeErrorText(err));
        hadTriggerFocusAtStart = true;
        return;
      }
      // Guarded result extraction: a foreign dialog result whose
      // array check/index read throws must surface through
      // reportError (finally still clears busy + refocuses) instead
      // of escaping pick() as an unhandled rejection.
      let path: string | null;
      try {
        // typeof-string check (round-48): a foreign dialog result
        // (number/object/array-of-non-strings) is no path at all —
        // never passed to the import as if it were a string path.
        const rawPath: unknown = Array.isArray(selected) ? selected[0] : selected;
        path = typeof rawPath === 'string' && rawPath !== '' ? rawPath : null;
      } catch (err) {
        if (!isCancelled(err)) reportError(safeErrorText(err));
        hadTriggerFocusAtStart = true;
        return;
      }
      if (!path) { hadTriggerFocusAtStart = true; return; }
      try { hadTriggerFocusAtStart = document.activeElement === triggerRef.current; } catch { /* keep the start capture */ }
      let importedItem: WallpaperItem | null = null;
      try {
        // The "Copying" status in its OWN try before the import: a throwing
        // onStatus must never block (or be reported as failing) the import.
        try { onStatus?.('Copying into your library…'); } catch { /* status only */ }
        importedItem = await importLocalWallpaper(path);
      } catch (err) {
        if (!isCancelled(err)) reportError(safeErrorText(err));
      }
      // Success callbacks OUTSIDE the import try/catch, each in its own
      // try: the import succeeded, so a throwing onImported must not be
      // reported as an import failure nor swallow the success status (and
      // vice versa).
      if (importedItem) {
        try { onImported?.(importedItem); } catch { /* success already landed */ }
        // Guarded success title (round-49): a throwing/non-string
        // `title` must still SEND the success status (with a generic
        // fallback) instead of the template throwing into the catch
        // and swallowing the confirmation entirely.
        let importedTitle = 'wallpaper';
        try {
          const rawTitle: unknown = (importedItem as { title?: unknown }).title;
          if (typeof rawTitle === 'string' && rawTitle.trim() !== '') importedTitle = rawTitle;
        } catch { importedTitle = 'wallpaper'; }
        try { onStatus?.(`Imported “${importedTitle}”.`); } catch { /* status only */ }
      }
    } finally {
      // importInFlightRef is NOT cleared here: refocusTrigger clears it
      // after its rAF/setTimeout settle check, so an away move in the
      // settle window is still recorded (and cancels the refocus).
      // Guarded notify + preserved refocus: a throwing busy notify must
      // never skip the settle refocus (sharedBusy itself is already
      // flipped before listeners run, and listeners are per-guarded).
      // Owner-gated clear (round-50): only the flight that still OWNS
      // the shared mark clears it — a superseded flight's finally must
      // never clear a newer flight's busy mark.
      if (sharedBusyOwner === ownFlight) {
        sharedBusyOwner = 0;
        try { setSharedBusy(false); } catch { /* notify guarded: refocus below still runs */ }
      }
      try { refocusTrigger(hadTriggerFocusAtStart); } catch { /* refocus guarded internally */ }
    }
  };

  return (
    <span className="local-import" ref={root}
      onKeyDown={(event) => {
        // Guarded key/repeat reads + preventDefault calls: a throwing
        // getter/method on a foreign event must not escape the handler.
        const keyValue = safeRead(() => event.key, '');
        const repeatValue = safeRead(() => event.repeat, false);
        // Enter/Space auto-repeat guard for ANY focused descendant (trigger
        // AND menuitems — the trigger's own guard below covers only itself):
        // a held key must not machine-gun picks or menu toggles.
        if (repeatValue && (keyValue === 'Enter' || keyValue === ' ' || keyValue === 'Spacebar')) safePreventDefault(event);
        // Menu keyboard navigation (role=menu): ArrowDown on the closed
        // trigger opens the menu to the first item; while open, arrows move
        // (wrapping) between items and Home/End jump to the ends.
        if (keyValue === 'ArrowDown' || keyValue === 'ArrowUp' || keyValue === 'Home' || keyValue === 'End') {
          if (!choosing) {
            if (keyValue !== 'ArrowDown' && keyValue !== 'ArrowUp') return;
            safePreventDefault(event);
            menuOpenFocusLastRef.current = keyValue === 'ArrowUp';
            setChoosing(true);
            return;
          }
          // preventDefault FIRST: the navigation keys must never scroll
          // the page, even when the item query below throws or comes
          // back empty.
          safePreventDefault(event);
          let items: HTMLElement[] = [];
          try { items = [...(root.current?.querySelectorAll<HTMLElement>('.menu-popover .menu-item:not(:disabled)') ?? [])]; } catch { items = []; }
          if (items.length === 0) return;
          let at = -1;
          try { at = items.indexOf(document.activeElement as HTMLElement); } catch { at = -1; }
          const next = keyValue === 'Home' ? 0
            : keyValue === 'End' ? items.length - 1
              : keyValue === 'ArrowDown' ? (at < 0 ? 0 : (at + 1) % items.length)
                : (at < 0 ? items.length - 1 : (at - 1 + items.length) % items.length);
          safeFocus(items[next]);
        }
      }}>
      <button ref={triggerRef} type="button" className="button" aria-haspopup="menu" aria-expanded={choosing} disabled={busy}
        onPointerDown={(event) => {
          // Closed-menu trigger press arm (round-51): touch/pen only — a
          // mouse drag-off fires no retargeted click on the trigger. Record
          // the press + a rect snapshot; the mount-level pointerup listener
          // arms the click suppression only if the release lands outside.
          const pointerType = safePointerType(event as unknown as Event);
          if (pointerType !== 'touch' && pointerType !== 'pen') return;
          if (closedTriggerPressRef.current) return;
          const rect = triggerRef.current ? safeBoundingRect(triggerRef.current) : null;
          closedTriggerPressRef.current = {
            pointerId: safePointerId(event as unknown as Event),
            left: rect?.left ?? Number.NaN, top: rect?.top ?? Number.NaN,
            right: rect?.right ?? Number.NaN, bottom: rect?.bottom ?? Number.NaN,
          };
        }}
        onKeyDown={(event) => {
          // Holding Enter/Space must not machine-gun the menu open/closed
          // on auto-repeat clicks: only the initial press activates.
          // Guarded key/repeat reads + preventDefault call.
          const keyValue = safeRead(() => event.key, '');
          if (safeRead(() => event.repeat, false) && (keyValue === 'Enter' || keyValue === ' ' || keyValue === 'Spacebar')) safePreventDefault(event);
        }}
        onClick={() => {
          // Touch/pen drag-off (round-50): the capture-retargeted click
          // following a drag-off release lands here — consume the
          // suppression arm and do NOT reopen the menu it just closed.
          if (suppressClickAfterDragOffRef.current) { suppressClickAfterDragOffRef.current = false; return; }
          const next = !choosing;
          setChoosing(next);
          // Closing via the trigger: the focused menu item unmounts, so
          // hand focus back to the trigger instead of dropping to <body>
          // (WKWebView buttons take no click focus on their own).
          if (!next) safeFocus(triggerRef.current);
        }}>
        <FolderInput size={14} />{busy ? 'Importing…' : label}
      </button>
      {choosing && (
        <div className="menu-popover" role="menu" aria-label="Import from computer">
          <button type="button" role="menuitem" className="menu-item" disabled={busy} onClick={() => void pick('folder')}>Folder with project.json</button>
          <button type="button" role="menuitem" className="menu-item" disabled={busy} onClick={() => void pick('video')}>Video file</button>
        </div>
      )}
    </span>
  );
};
