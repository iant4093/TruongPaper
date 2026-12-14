import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { expect, it, vi } from 'vitest';

const stage = readFileSync(new URL('../src-tauri/src/wallpaper-stage.js', import.meta.url), 'utf8');

function page(opts: { nullRootAtLoad?: boolean; reducedMotion?: boolean; computedOpacity?: string; computedOpacityThrows?: boolean; throwingStyleGetter?: boolean; throwingDisplaySetter?: boolean; throwingDisplayGetter?: boolean; throwingDisabledSetter?: boolean; throwingDisabledGetter?: boolean; rafThrowsOnce?: boolean; timerThrows?: boolean; throwingEventConstructor?: boolean; throwingHrefSetter?: boolean; parentMode?: 'absent' | 'self' | 'other' | 'throwing'; coverParentRig?: boolean; throwingCreateElement?: boolean; nullCreateElement?: boolean; throwingTextContent?: boolean; throwingRootAppend?: boolean; throwingObserverCtor?: boolean; throwingObserverObserve?: boolean; throwingCoverParentNode?: boolean; throwingCoverNextSibling?: boolean; appendOnlyCoverParent?: boolean; rootInsertBefore?: boolean; throwingDocumentElementGetter?: boolean; missingNatives?: boolean } = {}) {
  // Stateful cover presence (round-28 #3): the conceal CSS zeroes the
  // root's opacity while the cover is appended AND ACTIVE, so a
  // faithful getComputedStyle fake must return 0 in exactly that
  // window — a reveal reading under the active cover (the old
  // capture-after-append mutant) reads 0 where the natural value
  // belongs, and the fade pin below fails. Reveal's live read is only
  // faithful while the cover sheet is DISABLED: `display:none` on a
  // <style> element does NOT deactivate its sheet (a style element is
  // display:none by default and still applies), so covered-ness keys
  // on `disabled` ALONE (round-35) — the old fake also keyed on
  // display, letting a display-only neutralization read as uncovered.
  let coverAppended = false;
  // Round-30 #19: the fake cover carries a `disabled` field like the real
  // <style> element — neutralizing a sheet is `disabled = true` on the
  // element (display:none alone does NOT deactivate its sheet), so a
  // display-only fake could not distinguish the load-bearing leg.
  const cover = { textContent: '', style: { display: '' }, disabled: false, remove: vi.fn(() => { coverAppended = false; }) };
  // Round-35: `disabled` is a REAL accessor over an internal level (the
  // sheet state the cascade sees), recording every landed write in
  // disabledSets. The fault opts below redefine ONE side (throwing
  // getter or setter) while the internal level keeps tracking what the
  // sheet actually does — getComputedStyle reads the LEVEL, never the
  // possibly-throwing JS getter, exactly like a real cascade ignores a
  // throwing IDL getter on the element.
  let disabledLevel = false;
  const disabledSets: boolean[] = [];
  const recordDisabledSet = (value: boolean) => { disabledSets.push(Boolean(value)); disabledLevel = Boolean(value); };
  Object.defineProperty(cover, 'disabled', {
    configurable: true,
    enumerable: true,
    get: () => disabledLevel,
    set: recordDisabledSet,
  });
  // Round-31 #26: a cover whose `style` GETTER throws (exotic fake/engine):
  // the stage's guarded captures must not let it abort the reveal before
  // the load-bearing `disabled` leg runs.
  if (opts.throwingStyleGetter) {
    Object.defineProperty(cover, 'style', {
      configurable: true,
      get: () => { throw new Error('style getter exploded'); },
    });
  }
  // Round-33: a cover whose style DISPLAY SETTER throws (reads still
  // work): the reveal's independently-guarded neutralization legs must
  // not let the display refusal block the load-bearing `disabled` leg.
  if (opts.throwingDisplaySetter) {
    let displayLevel = '';
    Object.defineProperty(cover.style, 'display', {
      configurable: true,
      get: () => displayLevel,
      set: () => { throw new Error('display setter exploded'); },
    });
  }
  // Round-33 twin: a cover whose `disabled` SETTER throws: the display
  // leg (and the reveal as a whole) must still proceed — each
  // neutralization leg is guarded independently (round-30). The sheet
  // stays ENABLED (the refused write never lands in disabledLevel), so
  // under round-35 covered semantics the live read yields 0 — pinned in
  // that leg's fade-target assert.
  if (opts.throwingDisabledSetter) {
    Object.defineProperty(cover, 'disabled', {
      configurable: true,
      get: () => disabledLevel,
      set: () => { throw new Error('disabled setter exploded'); },
    });
  }
  // Round-35: a cover whose `disabled` GETTER throws (setter works): the
  // stage's guarded prior-state CAPTURE must swallow the throw and still
  // run the load-bearing neutralization + restore legs.
  if (opts.throwingDisabledGetter) {
    Object.defineProperty(cover, 'disabled', {
      configurable: true,
      get: () => { throw new Error('disabled getter exploded'); },
      set: recordDisabledSet,
    });
  }
  // Round-35: a cover whose style DISPLAY GETTER throws (setter works):
  // the guarded display capture must swallow it and the reveal proceed.
  if (opts.throwingDisplayGetter) {
    Object.defineProperty(cover.style, 'display', {
      configurable: true,
      get: () => { throw new Error('display getter exploded'); },
      // Writes land nowhere observable (the getter always throws) — the
      // setter exists so the stage's neutralization/restore writes run.
      set: () => {},
    });
  }
  // Round-33: mutable clock-fault toggles for the ready handshake —
  // `rafThrowsRemaining` consumes one fault per throwing rAF request;
  // `timerThrows` refuses every fallback arm until flipped off by a test.
  const clockFaults = { rafThrowsRemaining: opts.rafThrowsOnce ? 1 : 0, timerThrows: opts.timerThrows ?? false };
  // Round-34: mutable Event-constructor / location.href setter faults for
  // the ready-handshake + reveal-dispatch throw legs (flipped off by a
  // test to heal the platform for the retry).
  const eventFaults = { throwOnConstruct: opts.throwingEventConstructor ?? false };
  const hrefFaults = { throwOnSet: opts.throwingHrefSetter ?? false };
  // Round-42 #93: optional root.append refusal (conceal-init throw leg)
  // and an optional root.insertBefore rig (re-append fallback leg) —
  // insertBefore is present ONLY when rigged, or the re-append branch
  // order (parent → root.insertBefore → root.append) would change shape
  // for every other leg.
  const rootInsertBefore = vi.fn((el: unknown, _ref: unknown) => {
    if (el === cover) coverAppended = true;
    return el;
  });
  const root = {
    append: opts.throwingRootAppend
      ? vi.fn((_el: unknown) => { throw new Error('root append exploded'); })
      : vi.fn((el: unknown) => { if (el === cover) coverAppended = true; }),
    animate: vi.fn(() => ({})),
    ...(opts.rootInsertBefore ? { insertBefore: rootInsertBefore } : {}),
  };
  const dispatched: string[] = [];
  // location.href assignments are COUNTED (the ready handshake must send
  // exactly once; a plain field cannot distinguish one send from repeats).
  let hrefValue = '';
  let hrefSets = 0;
  const location: Record<string, unknown> = {};
  Object.defineProperty(location, 'href', {
    configurable: true,
    enumerable: true,
    get: () => hrefValue,
    set: (value: string) => {
      hrefSets += 1; // count ATTEMPTS (a throwing setter still consumed the call)
      if (hrefFaults.throwOnSet) throw new Error('location href setter exploded');
      hrefValue = value;
    },
  });
  const win: Record<string, unknown> = {
    location,
    dispatchEvent: (event: { type: string }) => {
      dispatched.push(event.type);
      return true;
    },
  };
  // Round-40 #27: top-frame gate rig — `window.parent` shape at eval:
  // 'absent' (default: no parent info → treated as top frame),
  // 'self' (parent === window: top frame), 'other' (parent !== window:
  // subframe), 'throwing' (cross-origin-feeling throwing getter →
  // fail-safe subframe skip). Set BEFORE runInNewContext below.
  if (opts.parentMode === 'self') {
    win.parent = win;
  } else if (opts.parentMode === 'other') {
    win.parent = {};
  } else if (opts.parentMode === 'throwing') {
    Object.defineProperty(win, 'parent', {
      configurable: true,
      get: () => { throw new Error('parent access exploded (cross-origin)'); },
    });
  }
  // Round-40 #28: cover re-append rig — a fake PARENT for the cover
  // carrying parentNode/nextSibling + insertBefore (which re-appends:
  // flips the covered state back on, like a real DOM insertion).
  const coverNextSibling = { marker: 'next-sibling-40' };
  const coverParentInsertBefore = vi.fn((el: unknown, _ref: unknown) => {
    if (el === cover) coverAppended = true;
    return el;
  });
  const coverParent = {
    insertBefore: coverParentInsertBefore,
    append: vi.fn((el: unknown) => { if (el === cover) coverAppended = true; }),
  };
  // Round-42 #93: append-only parent rig (no insertBefore — the
  // re-append fallback's second branch).
  const coverParentAppendOnly = vi.fn((el: unknown) => { if (el === cover) coverAppended = true; });
  if (opts.coverParentRig) {
    // Round-42 #93: throwing parentNode/nextSibling getters (reveal
    // capture guards) — each rigged independently.
    if (opts.throwingCoverParentNode) {
      Object.defineProperty(cover, 'parentNode', {
        configurable: true, enumerable: true,
        get: () => { throw new Error('cover parentNode getter exploded'); },
      });
    } else {
      (cover as unknown as Record<string, unknown>).parentNode = opts.appendOnlyCoverParent
        ? { append: coverParentAppendOnly }
        : coverParent;
    }
    if (opts.throwingCoverNextSibling) {
      Object.defineProperty(cover, 'nextSibling', {
        configurable: true, enumerable: true,
        get: () => { throw new Error('cover nextSibling getter exploded'); },
      });
    } else {
      (cover as unknown as Record<string, unknown>).nextSibling = coverNextSibling;
    }
  }
  // Round-42 #93: a cover whose textContent SETTER throws (conceal-init
  // leg — the stage guards the CSS assignment).
  if (opts.throwingTextContent) {
    Object.defineProperty(cover, 'textContent', {
      configurable: true, enumerable: true,
      get: () => '',
      set: () => { throw new Error('cover textContent setter exploded'); },
    });
  }
  // Recorded createElement tags: a tag-ignoring fake let a wrong-tag cover
  // (anything but the <style> the conceal CSS needs) pass silently.
  const createdTags: string[] = [];
  const document: Record<string, unknown> = {
    documentElement: opts.nullRootAtLoad ? null : root,
    // Round-42 #93: throwing / null-returning createElement rigs
    // (conceal-init legs — entry points must survive either way).
    createElement: (tag: string) => {
      createdTags.push(tag);
      if (opts.throwingCreateElement) throw new Error('createElement exploded');
      if (opts.nullCreateElement) return null;
      return cover;
    },
  };
  // Captured observer instances + callbacks: the conceal-on-<html>-appears
  // retry is unreachable unless a test can fire the registration the stage
  // made while documentElement was null.
  // Round-43 #93: throwing documentElement getter rig — conceal-init
  // reads must fail soft (no append, no retry observer, entry points
  // defined) and reveal must throw WITHOUT latching, so healing the
  // getter lets the retry reveal exactly once. Mutable fault switch.
  const documentElementFault = { throws: opts.throwingDocumentElementGetter ?? false, value: (document as { documentElement: unknown }).documentElement };
  if (opts.throwingDocumentElementGetter) {
    Object.defineProperty(document, 'documentElement', {
      configurable: true,
      enumerable: true,
      get() {
        if (documentElementFault.throws) throw new Error('documentElement getter exploded (round-43)');
        return documentElementFault.value;
      },
      set(v: unknown) { documentElementFault.value = v; },
    });
  }
  const observers: Array<{ cb: () => void; observe: ReturnType<typeof vi.fn>; disconnect: ReturnType<typeof vi.fn> }> = [];
  class FakeMutationObserver {
    // Round-42 #93: refusing observe() rig (conceal-retry install leg).
    observe = vi.fn(() => {
      if (opts.throwingObserverObserve) throw new Error('observer observe exploded');
    });
    disconnect = vi.fn();
    constructor(cb: () => void) {
      // Round-42 #93: throwing constructor rig — throws BEFORE recording,
      // like a platform refusal.
      if (opts.throwingObserverCtor) throw new Error('MutationObserver constructor exploded');
      observers.push({ cb, observe: this.observe, disconnect: this.disconnect });
    }
  }
  const matchMedia = vi.fn((_query: string) => ({ matches: opts.reducedMotion ?? false }));
  // Round-30 #19: cover neutralization state observed DURING each live
  // read — the fade pin below asserts the sheet was actually disabled
  // (not merely display:none) while reveal read the computed opacity,
  // and the throw-path pins assert `disabled` was restored afterwards.
  const disabledDuringReads: boolean[] = [];
  const displayDuringReads: string[] = [];
  const getComputedStyle = vi.fn((el: unknown) => {
    if (opts.computedOpacityThrows) throw new Error('getComputedStyle unavailable');
    // Round-37 #23: ELEMENT-AWARE fake — only the ROOT (documentElement)
    // carries the custom/covered opacity. A read on any OTHER element
    // (the cover <style>, a child) returns the default opacity '1',
    // exactly like the real cascade: the previous any-element fake
    // returned the cover-adjusted root value for every element, so a
    // stage reading the WRONG element (e.g. the cover) could still pass.
    // Round-38 #23: compare against the CURRENT documentElement, not the
    // load-time root — after the parser/reveal swaps documentElement for
    // a new root, reads on the NEW root must carry the custom/covered
    // opacity and reads on the REPLACED root must read default.
    if (el !== document.documentElement) return { opacity: '1' };
    // Internal sheet level (never the JS getter, which may throw): this
    // is the state the real cascade would see during the read.
    disabledDuringReads.push(disabledLevel);
    try { displayDuringReads.push(cover.style.display); } catch { displayDuringReads.push('<display getter throws>'); }
    // While the cover is appended and its sheet is ENABLED the root
    // computes to opacity 0 (`:root { opacity: 0 !important; }`).
    // Round-35: covered keys on `disabled` ALONE — display:none on the
    // style element does not deactivate its sheet, so a display-only
    // "neutralization" leaves the page covered (opacity 0).
    const covered = coverAppended && !disabledLevel;
    return { opacity: covered ? '0' : (opts.computedOpacity ?? '1') };
  });
  // Queued (NOT synchronous) frame/timer clocks: the ready handshake is a
  // double-rAF raced against a 200ms fallback — firing both synchronously
  // would collapse that timing and could not prove which path sent, or
  // that only one send happened.
  const rafQueue: Array<(time: number) => void> = [];
  const timers: Array<{ cb: () => void; delay: number | undefined }> = [];
  // Round-52 #93: the sandbox object is retained + returned so legs can
  // MUTATE globals post-eval (replace getComputedStyle/Event/timers on
  // the live context global) and prove which lookups the stage script
  // captured at load vs reads live per call. `missingNatives` omits
  // setTimeout/requestAnimationFrame from the sandbox entirely.
  const sandbox: Record<string, unknown> = {
    window: win,
    document,
    MutationObserver: FakeMutationObserver,
    matchMedia,
    getComputedStyle,
    Event: class {
      constructor(readonly type: string) {
        if (eventFaults.throwOnConstruct) throw new Error('Event constructor unavailable');
      }
    },
  };
  if (!opts.missingNatives) {
    sandbox.requestAnimationFrame = (cb: (time: number) => void) => {
      if (clockFaults.rafThrowsRemaining > 0) { clockFaults.rafThrowsRemaining -= 1; throw new Error('requestAnimationFrame unavailable'); }
      rafQueue.push(cb); return rafQueue.length;
    };
    sandbox.setTimeout = (cb: () => void, delay?: number) => {
      if (clockFaults.timerThrows) throw new Error('setTimeout unavailable');
      timers.push({ cb, delay }); return timers.length;
    };
  }
  runInNewContext(stage, sandbox);
  const reveal = win.__truongpaper_reveal as () => void;
  const signalReady = win.__truongpaper_signal_ready as (() => void) | undefined;
  const stepRaf = () => { const cb = rafQueue.shift(); if (cb) cb(0); };
  const fireTimers = () => { for (const timer of timers.splice(0)) timer.cb(); };
  return { cover, root, win, document, matchMedia, getComputedStyle, dispatched, reveal, observers, rafQueue, timers, signalReady, stepRaf, fireTimers, createdTags, disabledDuringReads, displayDuringReads, disabledSets, clockFaults, eventFaults, hrefFaults, documentElementFault, readyHrefSets: () => hrefSets, coverParent, coverParentInsertBefore, coverNextSibling, coverParentAppendOnly, rootInsertBefore, sandbox };
}

it('round-26: normal load conceals IMMEDIATELY (cover appended before any reveal) as a <style> carrying the opacity CSS', () => {
  const p = page();
  // The cover must be a <style> element holding the conceal rule — a
  // wrong tag or any other CSS text would leave the page visible (or
  // unstyled) until reveal, and append-only-on-retry legs cannot see it.
  expect(p.createdTags).toEqual(['style']);
  expect(p.cover.textContent).toBe(':root { opacity: 0 !important; }');
  // Root existed at load: conceal() appended it synchronously at eval —
  // deleting the initial conceal() call must fail HERE, not merely move
  // concealment to the observer-retry path (which never fires normally).
  expect(p.root.append).toHaveBeenCalledTimes(1);
  expect(p.root.append).toHaveBeenCalledWith(p.cover);
  expect(p.cover.remove).not.toHaveBeenCalled();
  expect(p.dispatched).toEqual([]);
  // Round-31 #23: with a root present at load, NO retry observer is
  // registered (it exists only for the null-root-at-load path below) — a
  // mutant registering it unconditionally would leak an observer that
  // re-conceals/disconnects on some later <html> insertion.
  expect(p.observers).toHaveLength(0);
});

it('stage reveal latches after a successful reveal (single dispatch, single fade)', () => {
  const p = page();
  p.reveal();
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-22: a throwing reveal sequence does not latch — the retry dispatches', () => {
  const p = page();
  // Round-29 #12: give the cover a NON-DEFAULT prior display so the
  // restore assert below can distinguish "restored to prior" from a
  // mutant hardcoding '' (or leaving the neutralized 'none' in place).
  p.cover.style.display = 'block';
  // First attempt: root.animate throws (the fallible leg).
  p.root.animate.mockImplementationOnce(() => {
    throw new TypeError('animate unavailable');
  });
  expect(() => p.reveal()).toThrow(/animate unavailable/);
  expect(p.dispatched).toEqual([]); // dispatch skipped by the throw
  // Round-27 #7: the cover must NOT have been removed by the throwing
  // attempt (removing it before the fallible fade left the page uncovered
  // at full opacity with no retry able to restore the conceal).
  expect(p.cover.remove).not.toHaveBeenCalled();
  // Round-29 #12: cover display RESTORED to its prior value after the
  // throw (the neutralization to 'none' must not stick — a stuck 'none'
  // leaves the page uncovered at full opacity with no retry able to
  // restore the conceal, exactly as a premature remove would).
  expect(p.cover.style.display).toBe('block');
  // Round-30 #19: the sheet was disabled during the live read, and the
  // throw path restored `disabled` to its prior value (false) — a stuck
  // `true` would leave a kept-alive cover node permanently inert.
  expect(p.disabledDuringReads).toEqual([true]);
  expect(p.cover.disabled).toBe(false);
  // Retry (the host's eval-with-retry): must run the whole reveal,
  // not return silently behind a latch set before the throw.
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(2);
  expect(p.cover.remove).toHaveBeenCalledTimes(1); // exactly once, on the retry
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  // And now it IS latched.
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(2);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-22: a throwing matchMedia does not latch either', () => {
  const p = page();
  p.matchMedia.mockImplementationOnce(() => {
    throw new Error('matchMedia unavailable');
  });
  expect(() => p.reveal()).toThrow(/matchMedia unavailable/);
  expect(p.dispatched).toEqual([]);
  expect(p.cover.remove).not.toHaveBeenCalled(); // still concealed after the throw
  expect(p.cover.style.display).toBe(''); // never neutralized: prior display untouched (#12)
  p.reveal();
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-27: a throwing getComputedStyle at reveal does not remove the cover; the retry reveals and removes it once', () => {
  // Throwing from the start: conceal appends unconditionally; reveal
  // reads getComputedStyle itself (cover neutralized) — and THAT throw
  // must propagate before cover.remove(), leaving the page concealed
  // (cover display restored) for the host retry.
  const p = page({ computedOpacityThrows: true });
  expect(p.root.append).toHaveBeenCalledTimes(1); // conceal appended despite the unreadable style
  // Round-29 #12: non-default prior display, same reasoning as the
  // animate-throw leg — the restore must reproduce THIS value.
  p.cover.style.display = 'block';
  expect(() => p.reveal()).toThrow(/getComputedStyle unavailable/);
  expect(p.cover.remove).not.toHaveBeenCalled();
  // Round-29 #12: display restored to prior after the throw (coverage
  // twin of the remove-not-called assert — a mutant that removes the
  // restore would leave 'none' and the page visibly uncovered).
  expect(p.cover.style.display).toBe('block');
  // Round-30 #19: `disabled` restored to its prior value after the
  // throwing read too (not left stuck at the neutralizing `true`).
  expect(p.cover.disabled).toBe(false);
  expect(p.dispatched).toEqual([]);
  expect(p.root.animate).not.toHaveBeenCalled();
  // Host retry once the platform read works again: full reveal, cover
  // removed exactly once, fade to the now-readable opacity.
  // Round-38 #22: the heal RETAINS element-awareness — only the root
  // carries the custom opacity; any other element still reads '1', so a
  // reveal reading the wrong element keeps failing this leg.
  // Round-39 #26: the heal fake ALSO retains the page()'s covered-state
  // semantics + disabledDuringReads recording, instead of returning
  // '0.42' unconditionally for the root: covered = cover still appended
  // (remove never called) AND its sheet ENABLED (cover.disabled false)
  // reads '0' — exactly the real cascade. The retry reveal neutralizes
  // via `disabled = true` BEFORE its live read, so the healed read must
  // record disabled=true and yield '0.42'; a display-only neutralization
  // mutant would read covered here ('0') and fail the fade pin below.
  // (The throwing first attempt recorded nothing: the fake throws at
  // entry, before the recording line.)
  expect(p.disabledDuringReads).toEqual([]);
  p.getComputedStyle.mockImplementation((el: unknown) => {
    const covered = p.cover.remove.mock.calls.length === 0 && !p.cover.disabled;
    const isRoot = el === p.document.documentElement;
    if (isRoot) p.disabledDuringReads.push(p.cover.disabled);
    return { opacity: isRoot ? (covered ? '0' : '0.42') : '1' };
  });
  expect(p.getComputedStyle(p.cover)).toEqual({ opacity: '1' });
  p.reveal();
  // Round-39 #26: the healed live read recorded the sheet DISABLED during
  // the read (the load-bearing neutralization), exactly once.
  expect(p.disabledDuringReads).toEqual([true]);
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.root.animate).toHaveBeenCalledWith(
    [{ opacity: 0 }, { opacity: '0.42' }],
    { id: 'truongpaper-reveal', duration: 180, easing: 'ease-out' },
  );
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  p.reveal();
  expect(p.cover.remove).toHaveBeenCalledTimes(1); // latched: no second removal
});

it('round-22: a null root at reveal time throws without latching; reveal succeeds once the root exists', () => {
  const p = page({ nullRootAtLoad: true });
  expect(() => p.reveal()).toThrow();
  expect(p.dispatched).toEqual([]);
  expect(p.cover.remove).not.toHaveBeenCalled(); // null-root throw keeps the cover
  // The parser creates <html>: the retry reveals for real.
  p.document.documentElement = p.root;
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  // The latch is keyed to (document, root) identity, not a bare boolean:
  // a NEW root element (documentElement replaced) must re-run the whole
  // reveal — fade on the new root, cover removal, second dispatch. A
  // boolean latch would swallow this re-reveal and leave the new root
  // unfaded/undispatched while passing every same-root pin above.
  const newRoot = { append: vi.fn(), animate: vi.fn(() => ({})) };
  p.document.documentElement = newRoot;
  p.reveal();
  expect(newRoot.animate).toHaveBeenCalledTimes(1);
  expect(p.root.animate).toHaveBeenCalledTimes(1); // old root not re-faded
  expect(p.cover.remove).toHaveBeenCalledTimes(2);
  expect(p.dispatched).toEqual(['truongpaper:revealed', 'truongpaper:revealed']);
  // And the new root is now the latched one.
  p.reveal();
  expect(newRoot.animate).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed', 'truongpaper:revealed']);
});

it('round-29 #13: reduced-motion + null root at reveal: reveal is DEFERRED (throws, no latch, no dispatch); once the root arrives the reduced reveal works exactly once', () => {
  // The reduced-motion branch skips the fade, so a null-root guard placed
  // only around the fade would latch `{root: null}` + dispatch here and
  // the conceal observer would then append the cover to the arriving
  // root — opacity 0 forever. The null-root throw must fire REGARDLESS
  // of motion preference, before any latch.
  const p = page({ nullRootAtLoad: true, reducedMotion: true });
  expect(() => p.reveal()).toThrow(/documentElement is null/);
  expect(p.dispatched).toEqual([]);
  expect(p.cover.remove).not.toHaveBeenCalled();
  expect(p.root.animate).not.toHaveBeenCalled();
  // Root arrives: the deferred reveal now runs (still reduced-motion:
  // no fade, cover removed once, dispatched once) and latches.
  p.document.documentElement = p.root;
  p.reveal();
  expect(p.matchMedia).toHaveBeenCalledWith('(prefers-reduced-motion: reduce)');
  expect(p.root.animate).not.toHaveBeenCalled();
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  p.reveal();
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-25: conceal-on-<html>-appears retry: a null root at load registers an observer that conceals + disconnects when <html> arrives', () => {
  const p = page({ nullRootAtLoad: true });
  // No root yet: nothing appended, and the stage must be watching for it.
  expect(p.root.append).not.toHaveBeenCalled();
  expect(p.observers).toHaveLength(1);
  expect(p.observers[0].observe).toHaveBeenCalledWith(p.document, { childList: true });
  // A callback firing while <html> STILL does not exist (some other node
  // was inserted) must hit the early-return guard: no conceal, and above
  // all NO disconnect — deleting that guard would disconnect on the
  // premature callback and the real <html> arrival would never conceal.
  p.observers[0].cb();
  p.observers[0].cb();
  expect(p.root.append).not.toHaveBeenCalled();
  expect(p.observers[0].disconnect).not.toHaveBeenCalled();
  // The parser creates <html>: firing the captured callback conceals onto
  // the new root and stops observing (one-shot retry).
  p.document.documentElement = p.root;
  p.observers[0].cb();
  expect(p.root.append).toHaveBeenCalledTimes(1);
  expect(p.root.append).toHaveBeenCalledWith(p.cover);
  expect(p.observers[0].disconnect).toHaveBeenCalledTimes(1);
});

it('round-25: ready handshake via double-rAF: no send after one frame, sent once after the second, never repeated', () => {
  const p = page();
  expect(p.signalReady).toBeTypeOf('function');
  p.signalReady!();
  // Scheduled, not sent synchronously; one frame is not enough (double-rAF).
  expect(p.win.location).toMatchObject({ href: '' });
  expect(p.readyHrefSets()).toBe(0);
  expect(p.rafQueue).toHaveLength(1);
  expect(p.timers).toEqual([expect.objectContaining({ delay: 200 })]);
  p.stepRaf();
  expect(p.readyHrefSets()).toBe(0);
  expect((p.win.location as { href: string }).href).toBe('');
  // Second frame: the ready navigation fires exactly once, correct href.
  p.stepRaf();
  expect((p.win.location as { href: string }).href).toBe('wpe://localhost/__truongpaper_ready__');
  expect(p.readyHrefSets()).toBe(1);
  // The 200ms fallback timer and any further frames must NOT re-send, and
  // re-calling signal_ready queues nothing (the scheduled latch).
  p.fireTimers();
  p.stepRaf();
  p.stepRaf();
  p.signalReady!();
  p.stepRaf();
  p.fireTimers();
  expect(p.readyHrefSets()).toBe(1);
});

it('round-25: ready handshake 200ms fallback: a throttled frame clock still sends once, and late frames do not re-send', () => {
  const p = page();
  p.signalReady!();
  // No rAF ever runs (covered desktop): the fallback timer sends.
  expect(p.timers.map((t) => t.delay)).toEqual([200]);
  p.fireTimers();
  expect((p.win.location as { href: string }).href).toBe('wpe://localhost/__truongpaper_ready__');
  expect(p.readyHrefSets()).toBe(1);
  // Frames arriving after the fallback must not send a second time.
  p.stepRaf();
  p.stepRaf();
  expect(p.readyHrefSets()).toBe(1);
});

it('round-25: reveal under prefers-reduced-motion skips the fade but still removes the cover and dispatches', () => {
  const p = page({ reducedMotion: true });
  p.reveal();
  expect(p.matchMedia).toHaveBeenCalledWith('(prefers-reduced-motion: reduce)');
  expect(p.root.animate).not.toHaveBeenCalled();
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it("round-25: reveal fade animates from 0 to the root's computed opacity with the pinned id/duration/easing", () => {
  const p = page({ computedOpacity: '0.42' });
  // Round-28 #3: the stateful fake returns 0 while the cover is
  // appended and active (asserted here so a fake that always returned
  // the natural value could not pass) — the fade target below must be
  // read with the cover neutralized, and a mutant reading under the
  // active cover (capture-after-append; reads this 0) fails the 0.42 pin.
  expect(p.getComputedStyle(p.root)).toEqual({ opacity: '0' });
  // Round-35 covered semantics: display:none ALONE does not neutralize a
  // real <style> sheet — with the sheet still enabled the root still
  // computes to 0. (Only `disabled` uncovers it, asserted next via the
  // reveal's own read.)
  p.cover.style.display = 'none';
  expect(p.getComputedStyle(p.root)).toEqual({ opacity: '0' });
  p.cover.style.display = '';
  // Round-37 #23: NON-ROOT reads default (element-aware fake) — the cover
  // element itself never computes to the root's custom/covered opacity.
  expect(p.getComputedStyle(p.cover)).toEqual({ opacity: '1' });
  // Round-30 #19: isolate the reveal's OWN live read — it must run with
  // the sheet disabled (the load-bearing neutralization for a real
  // <style>; display:none alone leaves the !important rule live).
  // Round-37 #23: clear the mock's call history too — the test's OWN
  // direct reads above would otherwise satisfy the called-with pin below
  // even if reveal never read computed style at all (self-pollution).
  p.disabledDuringReads.length = 0;
  p.displayDuringReads.length = 0;
  p.getComputedStyle.mockClear();
  p.reveal();
  expect(p.disabledDuringReads).toEqual([true]);
  expect(p.displayDuringReads).toEqual(['none']);
  // After a successful reveal the sheet is restored to its prior
  // (enabled) state before the cover node is removed.
  expect(p.cover.disabled).toBe(false);
  // Exactly ONE read since the clear — reveal's own live root read.
  expect(p.getComputedStyle).toHaveBeenCalledTimes(1);
  expect(p.getComputedStyle).toHaveBeenCalledWith(p.root);
  expect(p.matchMedia).toHaveBeenCalledWith('(prefers-reduced-motion: reduce)');
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.root.animate).toHaveBeenCalledWith(
    [{ opacity: 0 }, { opacity: '0.42' }],
    { id: 'truongpaper-reveal', duration: 180, easing: 'ease-out' },
  );
});

it('round-38 #23: getComputedStyle fake follows the CURRENT documentElement — a swapped-in root carries the custom opacity, the replaced root reads default', () => {
  const p = page({ computedOpacity: '0.42' });
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  // <html> is REPLACED (a fresh root element): the fake must key on the
  // CURRENT documentElement. The load-time-root compare read the new
  // root as a non-root ('1') and the replaced root as the root ('0.42')
  // — both wrong, and a reveal fading the new root to its custom
  // opacity could not be pinned.
  const newRoot = { append: vi.fn(), animate: vi.fn(() => ({})) };
  p.document.documentElement = newRoot;
  expect(p.getComputedStyle(newRoot)).toEqual({ opacity: '0.42' }); // current root: custom
  expect(p.getComputedStyle(p.root)).toEqual({ opacity: '1' }); // replaced root: default
  expect(p.getComputedStyle(p.cover)).toEqual({ opacity: '1' });
  // The re-reveal on the new root fades to the CURRENT root's opacity.
  p.reveal();
  expect(newRoot.animate).toHaveBeenCalledTimes(1);
  expect(newRoot.animate).toHaveBeenCalledWith(
    [{ opacity: 0 }, { opacity: '0.42' }],
    { id: 'truongpaper-reveal', duration: 180, easing: 'ease-out' },
  );
  expect(p.root.animate).toHaveBeenCalledTimes(1); // old root not re-faded
});

it('round-30 #19: a NON-DEFAULT prior cover disabled state is restored verbatim after a throwing reveal (not hardcoded enabled)', () => {
  const p = page();
  // Sentinel prior: sheet already disabled before reveal. The restore
  // must reproduce THIS value — a mutant hardcoding `disabled = false`
  // in the catch would pass the default-prior legs above but fail here.
  p.cover.disabled = true;
  p.cover.style.display = 'block';
  p.root.animate.mockImplementationOnce(() => {
    throw new TypeError('animate unavailable');
  });
  expect(() => p.reveal()).toThrow(/animate unavailable/);
  expect(p.cover.disabled).toBe(true); // restored to PRIOR, not forced false
  expect(p.cover.style.display).toBe('block');
  expect(p.cover.remove).not.toHaveBeenCalled();
  // Retry succeeds and removes the cover exactly once.
  p.reveal();
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-31 #25: cover.remove() THROWING at reveal restores display/disabled to prior and does not latch; retry succeeds', () => {
  const p = page();
  // Non-default priors again (round-30 #19 style): the restore after the
  // remove-throw must reproduce THESE, not hardcoded ''/false.
  p.cover.disabled = true;
  p.cover.style.display = 'block';
  // The fade succeeds, then cover.remove() itself throws (the fallible
  // leg AFTER animate in the guarded sequence).
  p.cover.remove.mockImplementationOnce(() => { throw new Error('remove exploded'); });
  expect(() => p.reveal()).toThrow(/remove exploded/);
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual([]); // no latch, no dispatch
  expect(p.cover.style.display).toBe('block'); // restored to prior, not stuck 'none'
  expect(p.cover.disabled).toBe(true); // restored to prior, not stuck at the neutralizing true-by-force or false
  // Retry (host eval-with-retry): the whole reveal re-runs and succeeds;
  // remove is attempted again (2 total calls, 1 success) and dispatches once.
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(2);
  expect(p.cover.remove).toHaveBeenCalledTimes(2);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  p.reveal();
  expect(p.cover.remove).toHaveBeenCalledTimes(2); // latched now
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-31 #26: a THROWING cover.style getter does not abort reveal — the disabled leg still neutralizes and the reveal completes', () => {
  const p = page({ throwingStyleGetter: true });
  // Precondition: reading cover.style really throws on this fake.
  expect(() => p.cover.style).toThrow(/style getter exploded/);
  // Reveal must still run: the guarded capture skips the display leg,
  // the load-bearing `disabled` neutralization + live read + fade +
  // remove + dispatch all happen (an unguarded capture would abort
  // before any of them).
  p.reveal();
  expect(p.disabledDuringReads).toEqual([true]); // sheet disabled during the live read
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.root.animate).toHaveBeenCalledWith(
    [{ opacity: 0 }, { opacity: '1' }],
    { id: 'truongpaper-reveal', duration: 180, easing: 'ease-out' },
  );
  expect(p.cover.disabled).toBe(false); // restored after the read
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-33: ready handshake — a THROWING requestAnimationFrame does not sink the handshake: the fallback timer still arms and sends (exactly once)', () => {
  const p = page({ rafThrowsOnce: true });
  expect(p.signalReady).toBeTypeOf('function');
  // Each leg is attempted independently: the timer leg arms, the rAF
  // leg's throw is caught, and with one leg armed the call neither
  // throws nor needs a retry — the fallback alone carries the send.
  expect(() => p.signalReady!()).not.toThrow();
  expect(p.timers).toEqual([expect.objectContaining({ delay: 200 })]);
  expect(p.rafQueue).toHaveLength(0); // the throwing rAF queued nothing
  expect(p.readyHrefSets()).toBe(0); // send is scheduled, not synchronous
  // The armed fallback sends; a host re-signal afterwards is a latched
  // no-op (no second timer, no re-send).
  p.fireTimers();
  expect((p.win.location as { href: string }).href).toBe('wpe://localhost/__truongpaper_ready__');
  expect(p.readyHrefSets()).toBe(1);
  p.signalReady!();
  expect(p.timers).toHaveLength(0);
  p.stepRaf();
  expect(p.readyHrefSets()).toBe(1);
  // Both legs refusing: neither arms, so the FIRST error propagates and
  // NO latch is set — once the clocks heal, the retry arms and sends.
  const q = page({ rafThrowsOnce: true, timerThrows: true });
  expect(() => q.signalReady!()).toThrow(/setTimeout unavailable/);
  expect(q.timers).toHaveLength(0);
  expect(q.rafQueue).toHaveLength(0);
  expect(q.readyHrefSets()).toBe(0);
  q.clockFaults.timerThrows = false;
  q.signalReady!();
  expect(q.timers).toEqual([expect.objectContaining({ delay: 200 })]);
  q.fireTimers();
  expect(q.readyHrefSets()).toBe(1);
});

it('round-33: ready handshake — a THROWING setTimeout fallback does not sink the handshake: rAF still arms and sends (exactly once)', () => {
  const p = page({ timerThrows: true });
  // The fallback leg throws and is caught; the double-rAF leg still
  // runs and arms, so the call does not throw and needs no retry — a
  // sequential-unguarded handshake would throw at the timer and never
  // queue a frame (every host retry re-throwing at the same timer).
  expect(() => p.signalReady!()).not.toThrow();
  expect(p.timers).toHaveLength(0); // the throwing fallback armed nothing
  expect(p.rafQueue).toHaveLength(1); // …but the frame leg armed
  expect(p.readyHrefSets()).toBe(0);
  p.stepRaf();
  expect(p.readyHrefSets()).toBe(0); // double-rAF: one frame is not enough
  p.stepRaf();
  expect((p.win.location as { href: string }).href).toBe('wpe://localhost/__truongpaper_ready__');
  expect(p.readyHrefSets()).toBe(1);
  // Latched: a re-signal queues nothing further (and the still-throwing
  // timer leg is never re-attempted behind the latch).
  p.signalReady!();
  expect(p.rafQueue).toHaveLength(0);
  p.stepRaf();
  p.fireTimers();
  expect(p.readyHrefSets()).toBe(1);
});

it('round-33: a THROWING cover.style display SETTER does not abort reveal — the disabled leg still neutralizes and the reveal completes', () => {
  const p = page({ throwingDisplaySetter: true });
  // Precondition: writing display really throws on this fake (reads work).
  expect(() => { p.cover.style.display = 'none'; }).toThrow(/display setter exploded/);
  // The guarded display write is refused, but the load-bearing sheet
  // `disabled` leg lands, the live read runs under it, and the reveal
  // completes (fade + remove + dispatch) — an unguarded display write
  // would abort the whole reveal before any of those.
  p.reveal();
  expect(p.disabledDuringReads).toEqual([true]); // sheet disabled during the live read
  expect(p.displayDuringReads).toEqual(['']); // display stayed at the prior (setter refused)
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.root.animate).toHaveBeenCalledWith(
    [{ opacity: 0 }, { opacity: '1' }],
    { id: 'truongpaper-reveal', duration: 180, easing: 'ease-out' },
  );
  expect(p.cover.disabled).toBe(false); // restored after the read
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-33: a THROWING cover disabled SETTER does not abort reveal — the display leg lands but does NOT neutralize (fade target 0), and the reveal completes', () => {
  const p = page({ throwingDisabledSetter: true });
  // Precondition: writing disabled really throws on this fake (reads work).
  expect(() => { p.cover.disabled = true; }).toThrow(/disabled setter exploded/);
  expect(p.cover.disabled).toBe(false); // the refused write never landed
  // The load-bearing leg is refused, but each leg is guarded
  // independently: display:none lands, the live read + fade + remove +
  // dispatch all run, and the restore's own refused write is swallowed
  // too. Round-35 covered semantics: display:none alone leaves the
  // sheet ENABLED in the cascade, so the read yields 0 and the fade
  // target is '0' (0→0) — the old fake's display-keyed covered calc
  // wrongly read '1' here and hid exactly this production truth.
  p.reveal();
  expect(p.disabledDuringReads).toEqual([false]); // setter refused: sheet stayed enabled during the read
  expect(p.displayDuringReads).toEqual(['none']); // the display leg landed
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.root.animate).toHaveBeenCalledWith(
    [{ opacity: 0 }, { opacity: '0' }],
    { id: 'truongpaper-reveal', duration: 180, easing: 'ease-out' },
  );
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  expect(p.cover.disabled).toBe(false); // still false: every refused write stayed refused, none leaked
});

it('round-35: a THROWING cover disabled GETTER does not abort reveal — guarded capture, neutralization + restore land, and a throwing first attempt stays retryable', () => {
  const p = page({ throwingDisabledGetter: true, computedOpacity: '0.42' });
  // Precondition: reading disabled really throws on this fake (writes work).
  expect(() => p.cover.disabled).toThrow(/disabled getter exploded/);
  // First attempt ALSO throws at animate: the reveal must propagate with
  // the cover restored (disabled write-back landed despite the unreadable
  // getter), no dispatch, no latch — the host retry re-runs it whole.
  p.root.animate.mockImplementationOnce(() => { throw new TypeError('animate unavailable'); });
  expect(() => p.reveal()).toThrow(/animate unavailable/);
  expect(p.dispatched).toEqual([]);
  expect(p.cover.remove).not.toHaveBeenCalled();
  expect(p.disabledSets).toEqual([true, false]); // neutralize, then restore-on-catch
  // Retry succeeds: capture still guarded, sheet disabled during the read
  // (internal level), fade to the natural target, remove + dispatch once.
  p.reveal();
  expect(p.disabledDuringReads).toEqual([true, true]);
  expect(p.disabledSets).toEqual([true, false, true, false]);
  expect(p.root.animate).toHaveBeenCalledTimes(2);
  expect(p.root.animate).toHaveBeenLastCalledWith(
    [{ opacity: 0 }, { opacity: '0.42' }],
    { id: 'truongpaper-reveal', duration: 180, easing: 'ease-out' },
  );
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-35: a THROWING style display GETTER does not abort reveal — guarded capture, disabled neutralization carries the read', () => {
  const p = page({ throwingDisplayGetter: true, computedOpacity: '0.42' });
  // Precondition: reading style.display really throws (writes work).
  expect(() => p.cover.style.display).toThrow(/display getter exploded/);
  p.reveal();
  expect(p.disabledDuringReads).toEqual([true]); // sheet disabled during the live read
  expect(p.displayDuringReads).toEqual(['<display getter throws>']);
  expect(p.root.animate).toHaveBeenCalledWith(
    [{ opacity: 0 }, { opacity: '0.42' }],
    { id: 'truongpaper-reveal', duration: 180, easing: 'ease-out' },
  );
  expect(p.disabledSets).toEqual([true, false]); // neutralize + restore landed
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-33: reduced-motion reveal NEVER reads getComputedStyle — a throwing read cannot abort it', () => {
  const p = page({ reducedMotion: true, computedOpacityThrows: true });
  // Precondition: the computed-style read really throws on this fake.
  expect(() => p.getComputedStyle(p.root)).toThrow(/getComputedStyle unavailable/);
  p.getComputedStyle.mockClear();
  // The reduced-motion branch skips neutralization + live read + fade
  // entirely: reveal removes the cover and dispatches without touching
  // the throwing read (a mutant reading unconditionally would abort
  // here and leave the page concealed, undispatched).
  p.reveal();
  expect(p.matchMedia).toHaveBeenCalledWith('(prefers-reduced-motion: reduce)');
  expect(p.getComputedStyle).not.toHaveBeenCalled();
  expect(p.root.animate).not.toHaveBeenCalled();
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  p.reveal();
  expect(p.cover.remove).toHaveBeenCalledTimes(1); // latched
});

it('round-34: a THROWING dispatchEvent does not latch — the retry re-runs and dispatches exactly once', () => {
  const p = page();
  p.cover.style.display = 'block'; // non-default prior (restore pin)
  const origDispatch = p.win.dispatchEvent as (event: { type: string }) => boolean;
  let armed = true;
  p.win.dispatchEvent = ((event: { type: string }) => {
    if (armed) { armed = false; throw new Error('dispatch exploded'); }
    return origDispatch(event);
  }) as never;
  expect(() => p.reveal()).toThrow(/dispatch exploded/);
  // No latch: the dispatch never landed, and the guarded sequence
  // restored the cover priors after the throw (fade + remove ran
  // before the dispatch leg, exactly as the ordering intends).
  expect(p.dispatched).toEqual([]);
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.cover.style.display).toBe('block');
  expect(p.cover.disabled).toBe(false);
  // Heal + retry (host eval-with-retry): the WHOLE reveal re-runs and
  // dispatches exactly once; a latch set before the dispatch would
  // swallow this retry and leave dispatched empty forever.
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(2);
  expect(p.cover.remove).toHaveBeenCalledTimes(2);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  p.reveal(); // latched now
  expect(p.root.animate).toHaveBeenCalledTimes(2);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-34: a THROWING Event constructor does not latch — the retry dispatches exactly once', () => {
  const p = page({ throwingEventConstructor: true });
  // Precondition: constructing the reveal event really throws.
  expect(() => p.reveal()).toThrow(/Event constructor unavailable/);
  expect(p.dispatched).toEqual([]);
  expect(p.cover.remove).toHaveBeenCalledTimes(1); // remove ran, dispatch leg threw
  p.eventFaults.throwOnConstruct = false;
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(2);
  expect(p.cover.remove).toHaveBeenCalledTimes(2);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']); // latched
});

it('round-34: reveal RE-ENTRANCY — a listener calling reveal during the dispatch gets a single fade/remove/dispatch', () => {
  const p = page();
  const origDispatch = p.win.dispatchEvent as (event: { type: string }) => boolean;
  let reentered = false;
  p.win.dispatchEvent = ((event: { type: string }) => {
    const result = origDispatch(event);
    if (!reentered) {
      reentered = true;
      // Synchronous re-entrant reveal from inside the dispatch: the
      // in-progress guard must turn it away (the latch is not set yet).
      p.reveal();
    }
    return result;
  }) as never;
  p.reveal();
  expect(reentered).toBe(true); // the listener really re-entered
  // …yet exactly one fade, one removal, one dispatch happened.
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  p.reveal(); // latched by the outer call
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-36 #26: reveal RE-ENTRANCY during matchMedia / getComputedStyle / root.animate — a synchronous re-entrant reveal from any leg gets the in-progress guard (single fade/remove/dispatch)', () => {
  // Leg A — re-enter from inside matchMedia (the FIRST fallible read,
  // after revealInProgress is set but before any fade/remove).
  {
    const p = page();
    let reentered = false;
    const realMatchMedia = p.matchMedia.getMockImplementation()!;
    p.matchMedia.mockImplementationOnce((query: string) => {
      reentered = true;
      p.reveal(); // synchronous re-entrant call mid-sequence
      return realMatchMedia(query);
    });
    p.reveal();
    expect(reentered).toBe(true); // the re-entry really happened
    expect(p.matchMedia).toHaveBeenCalledTimes(1); // inner call turned away before re-reading
    expect(p.root.animate).toHaveBeenCalledTimes(1);
    expect(p.cover.remove).toHaveBeenCalledTimes(1);
    expect(p.dispatched).toEqual(['truongpaper:revealed']);
    p.reveal(); // latched by the outer call
    expect(p.root.animate).toHaveBeenCalledTimes(1);
    expect(p.dispatched).toEqual(['truongpaper:revealed']);
  }
  // Leg B — re-enter from inside getComputedStyle (the live-opacity read,
  // cover neutralized at this point).
  {
    const p = page();
    let reentered = false;
    const realGetComputedStyle = p.getComputedStyle.getMockImplementation()!;
    p.getComputedStyle.mockImplementationOnce((el: unknown) => {
      reentered = true;
      p.reveal();
      return realGetComputedStyle(el);
    });
    p.reveal();
    expect(reentered).toBe(true);
    expect(p.getComputedStyle).toHaveBeenCalledTimes(1);
    expect(p.root.animate).toHaveBeenCalledTimes(1);
    expect(p.cover.remove).toHaveBeenCalledTimes(1);
    expect(p.dispatched).toEqual(['truongpaper:revealed']);
  }
  // Leg C — re-enter from inside root.animate (the fade itself).
  {
    const p = page();
    let reentered = false;
    p.root.animate.mockImplementationOnce(() => {
      reentered = true;
      p.reveal();
      return {};
    });
    p.reveal();
    expect(reentered).toBe(true);
    expect(p.root.animate).toHaveBeenCalledTimes(1); // inner call did not start a second fade
    expect(p.cover.remove).toHaveBeenCalledTimes(1);
    expect(p.dispatched).toEqual(['truongpaper:revealed']);
    p.reveal(); // latched
    expect(p.root.animate).toHaveBeenCalledTimes(1);
    expect(p.dispatched).toEqual(['truongpaper:revealed']);
  }
});

it('round-34: ready handshake — a THROWING location.href setter does not consume the send; the other armed leg still sends', () => {
  const p = page({ throwingHrefSetter: true });
  expect(p.signalReady).toBeTypeOf('function');
  p.signalReady!();
  expect(p.timers).toEqual([expect.objectContaining({ delay: 200 })]);
  expect(p.rafQueue).toHaveLength(1);
  // The fallback timer's send attempt THROWS in the href setter: the
  // attempt is counted but no value lands, and `sent` must NOT latch —
  // setting it before the assignment would no-op every retry below.
  expect(() => p.fireTimers()).toThrow(/href setter exploded/);
  expect(p.readyHrefSets()).toBe(1);
  expect((p.win.location as { href: string }).href).toBe('');
  // Heal the setter: the still-armed double-rAF leg sends (second frame;
  // the first frame alone must not send).
  p.hrefFaults.throwOnSet = false;
  p.stepRaf();
  expect(p.readyHrefSets()).toBe(1);
  expect((p.win.location as { href: string }).href).toBe('');
  p.stepRaf();
  expect((p.win.location as { href: string }).href).toBe('wpe://localhost/__truongpaper_ready__');
  expect(p.readyHrefSets()).toBe(2); // the failed attempt + the successful send
  // Latched after the success: no further attempts from any leg.
  p.fireTimers();
  p.stepRaf();
  p.stepRaf();
  p.signalReady!();
  p.stepRaf();
  expect(p.readyHrefSets()).toBe(2);
});

it('round-41 #41 (stage:940): pendingAttempts EXHAUSTION — both href legs throw → latch clears → heal → re-signal sends once; inner-rAF throw is counted as that leg exhausted', () => {
  // Leg A — BOTH legs' href sends throw: timer attempt exhausted, then
  // the double-rAF attempt exhausted. With pendingAttempts at 0 the
  // `scheduled` latch must CLEAR (sent still false), so a healed
  // re-signal re-arms and sends exactly once. A latched scheduled
  // would no-op the re-signal forever (ready never fires).
  const p = page({ throwingHrefSetter: true });
  p.signalReady!();
  expect(p.timers).toEqual([expect.objectContaining({ delay: 200 })]);
  expect(p.rafQueue).toHaveLength(1);
  expect(() => p.fireTimers()).toThrow(/href setter exploded/); // attempt 1 exhausted
  expect(p.readyHrefSets()).toBe(1);
  expect((p.win.location as { href: string }).href).toBe('');
  p.stepRaf(); // first frame: queues the inner send attempt only
  expect(p.readyHrefSets()).toBe(1);
  expect(() => p.stepRaf()).toThrow(/href setter exploded/); // attempt 2 exhausted → pending 0, latch clears
  expect(p.readyHrefSets()).toBe(2);
  // Heal + re-signal: re-arms (timer + frame queued)...
  p.hrefFaults.throwOnSet = false;
  p.signalReady!();
  expect(p.timers).toEqual([expect.objectContaining({ delay: 200 })]);
  expect(p.rafQueue).toHaveLength(1);
  // ...and sends EXACTLY once; every later leg/re-signal is latched off.
  p.fireTimers();
  expect((p.win.location as { href: string }).href).toBe('wpe://localhost/__truongpaper_ready__');
  expect(p.readyHrefSets()).toBe(3); // 2 failed attempts + 1 send
  p.stepRaf();
  p.stepRaf();
  p.signalReady!();
  p.fireTimers();
  expect(p.readyHrefSets()).toBe(3);
  // Leg B — inner-rAF THROW counted: the outer frame runs, the INNER
  // requestAnimationFrame throws → that leg is exhausted (counted,
  // error propagates to the frame caller). The timer leg then throws
  // its href send → both exhausted → latch clears on the healed
  // re-signal. If the inner throw were NOT counted, pendingAttempts
  // would stick at 1 and the re-signal would no-op behind the latch.
  const q = page({ throwingHrefSetter: true });
  q.signalReady!();
  expect(q.timers).toEqual([expect.objectContaining({ delay: 200 })]);
  expect(q.rafQueue).toHaveLength(1);
  q.clockFaults.rafThrowsRemaining = 1; // next rAF request (the INNER one) throws
  expect(() => q.stepRaf()).toThrow(/requestAnimationFrame unavailable/);
  expect(q.readyHrefSets()).toBe(0); // the inner throw never reached a send
  expect(() => q.fireTimers()).toThrow(/href setter exploded/); // timer attempt exhausted → pending 0
  expect(q.readyHrefSets()).toBe(1);
  q.hrefFaults.throwOnSet = false;
  q.signalReady!();
  expect(q.timers).toEqual([expect.objectContaining({ delay: 200 })]); // RE-ARMED: inner throw was counted
  expect(q.rafQueue).toHaveLength(1);
  q.fireTimers();
  expect((q.win.location as { href: string }).href).toBe('wpe://localhost/__truongpaper_ready__');
  expect(q.readyHrefSets()).toBe(2); // 1 failed timer attempt + 1 send
});

it('round-40 #27: top-frame gate — parent===window proceeds to conceal; parent!==window skips conceal (incl. the null-root observer); throwing parent getter fail-safe skips; absent parent treated as top', () => {
  // parent === window (top frame): conceal proceeds exactly like the
  // legacy absent-parent shape.
  const top = page({ parentMode: 'self' });
  expect(top.root.append).toHaveBeenCalledTimes(1);
  expect(top.root.append).toHaveBeenCalledWith(top.cover);
  expect(top.observers).toHaveLength(0);

  // parent !== window (subframe): NO conceal append — the host reveals
  // only the top document, so a concealed subframe would stay at
  // opacity 0 forever. Reveal still runs harmlessly (its remove is a
  // no-op on the never-appended cover; the dispatch still lands).
  const sub = page({ parentMode: 'other' });
  expect(sub.root.append).not.toHaveBeenCalled();
  expect(sub.observers).toHaveLength(0);
  sub.reveal();
  expect(sub.dispatched).toEqual(['truongpaper:revealed']);

  // Subframe + null root at load: the conceal-retry observer is ALSO
  // gated (registering it in a subframe would conceal the subframe
  // when <html> arrives — the forever-hidden bug the gate exists for).
  const subNull = page({ parentMode: 'other', nullRootAtLoad: true });
  expect(subNull.root.append).not.toHaveBeenCalled();
  expect(subNull.observers).toHaveLength(0);

  // Throwing parent getter (cross-origin-feeling access): eval must
  // NOT throw, and the fail-safe is the subframe skip (never risk an
  // unrevealed forever-hidden frame) — again incl. no observer.
  const throwing = page({ parentMode: 'throwing', nullRootAtLoad: true });
  expect(throwing.root.append).not.toHaveBeenCalled();
  expect(throwing.observers).toHaveLength(0);
  const throwingRoot = page({ parentMode: 'throwing' });
  expect(throwingRoot.root.append).not.toHaveBeenCalled();

  // Absent parent (the pre-gate fake shape every leg above relies on):
  // cannot prove a subframe, so it is treated as top and conceals.
  const absent = page({ parentMode: 'absent' });
  expect(absent.root.append).toHaveBeenCalledTimes(1);
});

it('round-40 #28: cover RE-APPEND on dispatch throw — captured parent insertBefore(cover, nextSibling) restores concealment for the retry', () => {
  const p = page({ coverParentRig: true });
  p.cover.style.display = 'block'; // non-default prior (restore pin)
  const origDispatch = p.win.dispatchEvent as (event: { type: string }) => boolean;
  let armed = true;
  p.win.dispatchEvent = ((event: { type: string }) => {
    if (armed) { armed = false; throw new Error('dispatch exploded'); }
    return origDispatch(event);
  }) as never;
  expect(() => p.reveal()).toThrow(/dispatch exploded/);
  expect(p.dispatched).toEqual([]);
  // The cover removal LANDED before the throwing dispatch, so the
  // catch must RE-APPEND it at the captured position — via the
  // captured parentNode's insertBefore with the captured nextSibling,
  // NOT a blind root append.
  expect(p.coverParentInsertBefore).toHaveBeenCalledTimes(1);
  expect(p.coverParentInsertBefore).toHaveBeenCalledWith(p.cover, p.coverNextSibling);
  expect(p.coverParent.append).not.toHaveBeenCalled();
  // Concealed-for-retry state actually restored: display/disabled back
  // to priors AND the cover present again (covered read = opacity 0).
  expect(p.cover.style.display).toBe('block');
  expect(p.cover.disabled).toBe(false);
  expect(p.getComputedStyle(p.root)).toEqual({ opacity: '0' });
  // Heal + retry: whole reveal re-runs, remove lands again, dispatch
  // succeeds once, and NO further re-append happens on success.
  p.reveal();
  expect(p.cover.remove).toHaveBeenCalledTimes(2);
  expect(p.coverParentInsertBefore).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-40 #28: cover re-append FALLBACK — no captured parent: root.append restores concealment on dispatch throw', () => {
  const p = page();
  expect(p.root.append).toHaveBeenCalledTimes(1); // conceal only
  const origDispatch = p.win.dispatchEvent as (event: { type: string }) => boolean;
  let armed = true;
  p.win.dispatchEvent = ((event: { type: string }) => {
    if (armed) { armed = false; throw new Error('dispatch exploded'); }
    return origDispatch(event);
  }) as never;
  expect(() => p.reveal()).toThrow(/dispatch exploded/);
  // Fallback leg (no parentNode/nextSibling on this fake): re-appended
  // to the reveal root — concealed again for the host retry.
  expect(p.root.append).toHaveBeenCalledTimes(2);
  expect(p.root.append).toHaveBeenLastCalledWith(p.cover);
  expect(p.getComputedStyle(p.root)).toEqual({ opacity: '0' });
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  expect(p.root.append).toHaveBeenCalledTimes(2); // success path appends nothing
});

it('round-40 #28: cover.remove() THROWING → NO re-append (removal never landed; a double-append would duplicate the cover)', () => {
  const p = page({ coverParentRig: true });
  p.cover.style.display = 'block';
  p.cover.remove.mockImplementationOnce(() => { throw new Error('remove exploded'); });
  expect(() => p.reveal()).toThrow(/remove exploded/);
  // coverRemoved stayed false (the remove itself threw), so the catch
  // must NOT re-append: insertBefore untouched, root append still the
  // single conceal call — and the cover never left, so still covered.
  expect(p.coverParentInsertBefore).not.toHaveBeenCalled();
  expect(p.root.append).toHaveBeenCalledTimes(1);
  expect(p.cover.style.display).toBe('block');
  expect(p.cover.disabled).toBe(false);
  expect(p.getComputedStyle(p.root)).toEqual({ opacity: '0' });
  expect(p.dispatched).toEqual([]);
  // Retry succeeds whole; still no re-append on the success path.
  p.reveal();
  expect(p.cover.remove).toHaveBeenCalledTimes(2);
  expect(p.coverParentInsertBefore).not.toHaveBeenCalled();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-40 #28: cover re-append when the captured parent insertBefore THROWS → root.append fallback still restores concealment (original dispatch error propagates)', () => {
  const p = page({ coverParentRig: true });
  const origDispatch = p.win.dispatchEvent as (event: { type: string }) => boolean;
  let armed = true;
  p.win.dispatchEvent = ((event: { type: string }) => {
    if (armed) { armed = false; throw new Error('dispatch exploded'); }
    return origDispatch(event);
  }) as never;
  p.coverParentInsertBefore.mockImplementationOnce(() => { throw new Error('insertBefore exploded'); });
  // The DISPATCH error is the one that propagates (the re-append's own
  // throw is contained by its fallback), and concealment is restored
  // via the root-append fallback leg.
  expect(() => p.reveal()).toThrow(/dispatch exploded/);
  expect(p.coverParentInsertBefore).toHaveBeenCalledTimes(1);
  expect(p.root.append).toHaveBeenCalledTimes(2); // conceal + fallback re-append
  expect(p.root.append).toHaveBeenLastCalledWith(p.cover);
  expect(p.getComputedStyle(p.root)).toEqual({ opacity: '0' });
  expect(p.dispatched).toEqual([]);
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-41 #52 (stage:982): subframe + dispatch-throw CROSSED leg — the subframe skip applies on the throw path too: NO re-append ever conceals the subframe', () => {
  // Cross of the top-frame gate (#27) with the dispatch-throw re-append
  // (#28): in a subframe the cover was never appended, so a throwing
  // dispatch's catch must NOT re-append it (neither via the captured
  // parent's insertBefore nor the root.append fallback) — concealing
  // the subframe on the retry path is the forever-hidden bug the gate
  // exists to prevent, dispatch throw or not.
  const p = page({ parentMode: 'other', coverParentRig: true });
  expect(p.root.append).not.toHaveBeenCalled(); // subframe: no conceal
  const origDispatch = p.win.dispatchEvent as (event: { type: string }) => boolean;
  let armed = true;
  p.win.dispatchEvent = ((event: { type: string }) => {
    if (armed) { armed = false; throw new Error('dispatch exploded (subframe cross41)'); }
    return origDispatch(event);
  }) as never;
  expect(() => p.reveal()).toThrow(/dispatch exploded \(subframe cross41\)/);
  expect(p.dispatched).toEqual([]);
  // Throw path: still NO concealment of the subframe by any route.
  expect(p.coverParentInsertBefore).not.toHaveBeenCalled();
  expect(p.coverParent.append).not.toHaveBeenCalled();
  expect(p.root.append).not.toHaveBeenCalled();
  // Heal + retry: dispatch lands, and STILL nothing was ever appended.
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  expect(p.coverParentInsertBefore).not.toHaveBeenCalled();
  expect(p.root.append).not.toHaveBeenCalled();
});

// ---------------------------------------------------------------------------
// Round-42 slice 93: conceal-init fault legs — the entry points are defined
// BEFORE any conceal work and the whole init is guarded, so a refusing
// createElement / textContent / append / observer must skip only the
// conceal, never the handshake: __truongpaper_signal_ready and
// __truongpaper_reveal stay defined and reveal still works.

function armDispatchThrowOnce(p: ReturnType<typeof page>) {
  const origDispatch = p.win.dispatchEvent as (event: { type: string }) => boolean;
  let armed = true;
  p.win.dispatchEvent = ((event: { type: string }) => {
    if (armed) { armed = false; throw new Error('dispatch exploded (round-42)'); }
    return origDispatch(event);
  }) as never;
}

it('round-42 #93: createElement THROWS at load — entry points defined, signal-ready sends, reveal works (no conceal)', () => {
  const p = page({ throwingCreateElement: true });
  expect(p.createdTags).toEqual(['style']);
  expect(typeof p.signalReady).toBe('function');
  expect(typeof p.reveal).toBe('function');
  expect(p.root.append).not.toHaveBeenCalled();
  // Handshake leg: signal-ready arms timer + double-rAF; frames send once.
  p.signalReady!();
  p.stepRaf(); p.stepRaf();
  expect(p.readyHrefSets()).toBe(1);
  // Reveal leg: never concealed, still fades + dispatches + latches.
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-42 #93: createElement returns NULL — entry points defined, reveal works (no conceal)', () => {
  const p = page({ nullCreateElement: true });
  expect(p.createdTags).toEqual(['style']);
  expect(typeof p.signalReady).toBe('function');
  expect(typeof p.reveal).toBe('function');
  expect(p.root.append).not.toHaveBeenCalled();
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-42 #93: cover textContent setter THROWS — conceal skipped, entry points defined, reveal works', () => {
  const p = page({ throwingTextContent: true });
  expect(p.createdTags).toEqual(['style']);
  expect(typeof p.signalReady).toBe('function');
  expect(typeof p.reveal).toBe('function');
  // The CSS assignment was refused (fake getter reads ''), but the cover
  // element still appended — the init guard swallows per-leg.
  expect(p.cover.textContent).toBe('');
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-42 #93: root.append THROWS at conceal — entry points defined, reveal works', () => {
  const p = page({ throwingRootAppend: true });
  expect(p.root.append).toHaveBeenCalledTimes(1); // the refused conceal attempt
  expect(typeof p.signalReady).toBe('function');
  expect(typeof p.reveal).toBe('function');
  p.signalReady!();
  p.stepRaf(); p.stepRaf();
  expect(p.readyHrefSets()).toBe(1);
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  // Success path appends nothing further.
  expect(p.root.append).toHaveBeenCalledTimes(1);
});

it('round-42 #93: MutationObserver CONSTRUCTOR throws (null-root retry install) — entry points defined, reveal works once root lands', () => {
  const p = page({ nullRootAtLoad: true, throwingObserverCtor: true });
  expect(p.observers).toHaveLength(0); // ctor refused before recording
  expect(typeof p.signalReady).toBe('function');
  expect(typeof p.reveal).toBe('function');
  // Root arrives later (parser): reveal still works whole.
  (p.document as { documentElement: unknown }).documentElement = p.root;
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-42 #93: observer.observe THROWS (null-root retry install) — entry points defined, reveal works once root lands', () => {
  const p = page({ nullRootAtLoad: true, throwingObserverObserve: true });
  expect(p.observers).toHaveLength(1); // constructed, then observe refused
  expect(p.observers[0].observe).toHaveBeenCalledTimes(1);
  expect(typeof p.signalReady).toBe('function');
  expect(typeof p.reveal).toBe('function');
  (p.document as { documentElement: unknown }).documentElement = p.root;
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-42 #93: cover.parentNode getter THROWS at reveal — success branch: reveal proceeds (capture falls back to null)', () => {
  const p = page({ coverParentRig: true, throwingCoverParentNode: true });
  p.reveal();
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  expect(p.coverParentInsertBefore).not.toHaveBeenCalled();
});

it('round-42 #93: cover.parentNode getter THROWS at reveal — throw branch: re-append falls back past the uncapturable parent to root.append', () => {
  const p = page({ coverParentRig: true, throwingCoverParentNode: true });
  expect(p.root.append).toHaveBeenCalledTimes(1); // conceal
  armDispatchThrowOnce(p);
  expect(() => p.reveal()).toThrow(/dispatch exploded \(round-42\)/);
  // parentNode capture threw → null: no parent insertBefore/append; the
  // root.append fallback re-conceals for the retry.
  expect(p.coverParentInsertBefore).not.toHaveBeenCalled();
  expect(p.coverParent.append).not.toHaveBeenCalled();
  expect(p.root.append).toHaveBeenCalledTimes(2);
  expect(p.root.append).toHaveBeenLastCalledWith(p.cover);
  expect(p.getComputedStyle(p.root)).toEqual({ opacity: '0' });
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-42 #93: cover.nextSibling getter THROWS at reveal — success branch proceeds; throw branch re-appends via parent insertBefore(cover, null)', () => {
  // Success branch: capture falls back to null, removal + dispatch land,
  // and no re-append runs at all.
  const ok = page({ coverParentRig: true, throwingCoverNextSibling: true });
  ok.reveal();
  expect(ok.dispatched).toEqual(['truongpaper:revealed']);
  expect(ok.coverParentInsertBefore).not.toHaveBeenCalled();
  // Throw branch: the removal landed, nextSibling captured as null, so
  // the re-append inserts before null (append position) on the parent.
  const p = page({ coverParentRig: true, throwingCoverNextSibling: true });
  armDispatchThrowOnce(p);
  expect(() => p.reveal()).toThrow(/dispatch exploded \(round-42\)/);
  expect(p.coverParentInsertBefore).toHaveBeenCalledTimes(1);
  expect(p.coverParentInsertBefore).toHaveBeenCalledWith(p.cover, null);
  expect(p.getComputedStyle(p.root)).toEqual({ opacity: '0' });
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-42 #93: insertBefore fallback — append-only parent (no insertBefore): re-append uses parent.append on dispatch throw', () => {
  const p = page({ coverParentRig: true, appendOnlyCoverParent: true });
  expect(p.root.append).toHaveBeenCalledTimes(1); // conceal
  armDispatchThrowOnce(p);
  expect(() => p.reveal()).toThrow(/dispatch exploded \(round-42\)/);
  // Parent has no insertBefore: the append branch restores concealment.
  expect(p.coverParentAppendOnly).toHaveBeenCalledTimes(1);
  expect(p.coverParentAppendOnly).toHaveBeenCalledWith(p.cover);
  expect(p.root.append).toHaveBeenCalledTimes(1); // root fallback NOT used
  expect(p.getComputedStyle(p.root)).toEqual({ opacity: '0' });
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  expect(p.coverParentAppendOnly).toHaveBeenCalledTimes(1);
});

it('round-42 #93: insertBefore fallback — no captured parent: root.insertBefore(cover, nextSibling) restores concealment on dispatch throw', () => {
  const p = page({ rootInsertBefore: true });
  expect(p.root.append).toHaveBeenCalledTimes(1); // conceal
  armDispatchThrowOnce(p);
  expect(() => p.reveal()).toThrow(/dispatch exploded \(round-42\)/);
  // No parent captured: root.insertBefore is preferred over root.append.
  expect(p.rootInsertBefore).toHaveBeenCalledTimes(1);
  expect(p.rootInsertBefore).toHaveBeenCalledWith(p.cover, null);
  expect(p.root.append).toHaveBeenCalledTimes(1);
  expect(p.getComputedStyle(p.root)).toEqual({ opacity: '0' });
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  expect(p.root.append).toHaveBeenCalledTimes(1); // success appends nothing
});

it('round-43 #93: documentElement getter THROWS at load — entry points defined, no conceal, no retry observer; reveal throws UNLATCHED and succeeds once healed', () => {
  const p = page({ throwingDocumentElementGetter: true });
  expect(typeof p.signalReady).toBe('function');
  expect(typeof p.reveal).toBe('function');
  // Conceal-init reads (conceal + the null-root observer check) threw
  // and were swallowed per-leg: nothing appended, no observer.
  expect(p.root.append).not.toHaveBeenCalled();
  expect(p.observers).toHaveLength(0);
  // Reveal's root read throws BEFORE any latch/in-progress mark: no
  // fade, no dispatch, and the retry below is not deduped away.
  expect(() => p.reveal()).toThrow(/documentElement getter exploded \(round-43\)/);
  expect(p.dispatched).toEqual([]);
  expect(p.root.animate).not.toHaveBeenCalled();
  // Heal: the retry reveals exactly once and latches after success.
  p.documentElementFault.throws = false;
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-43 #93: re-append ALL-THROW cross — parent insertBefore throws AND root.append throws: original dispatch error propagates, no latch, retry succeeds', () => {
  const p = page({ coverParentRig: true, throwingRootAppend: true });
  expect(p.root.append).toHaveBeenCalledTimes(1); // conceal attempt refused
  armDispatchThrowOnce(p);
  p.coverParentInsertBefore.mockImplementationOnce(() => { throw new Error('insertBefore exploded (round-43)'); });
  // The dispatch error is the one that propagates — the re-append's
  // own throws (parent insertBefore, then the root.append fallback)
  // are contained inside the catch.
  expect(() => p.reveal()).toThrow(/dispatch exploded \(round-42\)/);
  expect(p.coverParentInsertBefore).toHaveBeenCalledTimes(1);
  expect(p.root.append).toHaveBeenCalledTimes(2); // conceal + fallback attempt (both refused)
  expect(p.dispatched).toEqual([]);
  // Unlatched: the retry (now insertBefore healthy) reveals whole —
  // animate ran on both attempts, dispatch lands exactly once.
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(2);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-43 #93: re-append all-throw cross (no-parent variant) — root.insertBefore throws AND root.append throws: original error propagates, retry succeeds', () => {
  const p = page({ rootInsertBefore: true, throwingRootAppend: true });
  expect(p.root.append).toHaveBeenCalledTimes(1); // conceal attempt refused
  armDispatchThrowOnce(p);
  p.rootInsertBefore.mockImplementationOnce(() => { throw new Error('root insertBefore exploded (round-43)'); });
  expect(() => p.reveal()).toThrow(/dispatch exploded \(round-42\)/);
  expect(p.rootInsertBefore).toHaveBeenCalledTimes(1);
  expect(p.root.append).toHaveBeenCalledTimes(2); // fallback attempt (refused, swallowed)
  expect(p.dispatched).toEqual([]);
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  expect(p.root.append).toHaveBeenCalledTimes(2); // success path appends nothing
});

it('round-45 #93: append-only parent append THROWS on re-append — root.append fallback restores concealment, original dispatch error propagates, retry succeeds', () => {
  const p = page({ coverParentRig: true, appendOnlyCoverParent: true });
  expect(p.root.append).toHaveBeenCalledTimes(1); // conceal
  armDispatchThrowOnce(p);
  p.coverParentAppendOnly.mockImplementationOnce(() => { throw new Error('append-only parent append exploded45'); });
  expect(() => p.reveal()).toThrow(/dispatch exploded \(round-42\)/);
  // The append-only parent threw: the catch's inner fallback re-appends
  // to the ROOT (second branch of the re-append catch), restoring
  // concealment for the retry.
  expect(p.coverParentAppendOnly).toHaveBeenCalledTimes(1);
  expect(p.root.append).toHaveBeenCalledTimes(2);
  expect(p.root.append).toHaveBeenLastCalledWith(p.cover);
  expect(p.getComputedStyle(p.root)).toEqual({ opacity: '0' });
  expect(p.dispatched).toEqual([]);
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  expect(p.coverParentAppendOnly).toHaveBeenCalledTimes(1); // success path appends nothing
});

it('round-45 #93: display-restore THROW on the catch path — guarded (disabled restore + re-append still run, original error propagates, retry succeeds)', () => {
  const p = page({ throwingDisplaySetter: true });
  expect(p.root.append).toHaveBeenCalledTimes(1); // conceal
  armDispatchThrowOnce(p);
  expect(() => p.reveal()).toThrow(/dispatch exploded \(round-42\)/);
  // disabledSets: neutralize [true], post-animate restore [false],
  // catch-path restore [false] — the LAST write only lands if the
  // throwing display-restore write before it was guarded (an unguarded
  // restore throw would escape the catch and skip it + the re-append).
  expect(p.disabledSets).toEqual([true, false, false]);
  expect(p.root.append).toHaveBeenCalledTimes(2); // catch re-append ran
  expect(p.getComputedStyle(p.root)).toEqual({ opacity: '0' });
  expect(p.dispatched).toEqual([]);
  // Retry: display writes still throw (both legs guarded), reveal lands.
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  expect(p.disabledSets).toEqual([true, false, false, true, false]);
});

it('round-45 #93: null-root observer append-throw ORDERING — a throwing conceal append must NOT disconnect the observer; healed retry conceals + disconnects once', () => {
  const p = page({ nullRootAtLoad: true, throwingRootAppend: true });
  expect(p.observers).toHaveLength(1);
  expect(p.root.append).not.toHaveBeenCalled();
  p.document.documentElement = p.root;
  // Root lands but append refuses: conceal() throws BEFORE the
  // observer's disconnect line (the throw reaches the callback's
  // dispatcher, as a real MutationObserver callback throw would), so
  // the one-shot observer stays armed for the next mutation instead
  // of being spent unconcealed.
  expect(() => p.observers[0].cb()).toThrow(/root append exploded/);
  expect(p.root.append).toHaveBeenCalledTimes(1);
  expect(p.observers[0].disconnect).not.toHaveBeenCalled();
  // Heal append: the next callback conceals and only NOW disconnects.
  (p.root.append as ReturnType<typeof vi.fn>).mockImplementation(() => undefined);
  p.observers[0].cb();
  expect(p.root.append).toHaveBeenCalledTimes(2);
  expect(p.root.append).toHaveBeenLastCalledWith(p.cover);
  expect(p.observers[0].disconnect).toHaveBeenCalledTimes(1);
});

it('round-46 #93: reduced-motion × dispatch-throw CROSS — no fade ran, removal landed, catch re-appends + restores priors, retry dispatches exactly once', () => {
  // Cross of the reduced-motion branch (fade skipped entirely: no
  // neutralization writes, no animate) with the dispatch-throw leg
  // (round-34/40, exercised only on the fade path before): the removal
  // still lands before the throwing dispatch, so the catch must
  // re-append the cover and restore priors for the host retry.
  const p = page({ reducedMotion: true });
  p.cover.style.display = 'block'; // non-default prior display (restore pin)
  expect(p.root.append).toHaveBeenCalledTimes(1); // conceal only
  armDispatchThrowOnce(p);
  expect(() => p.reveal()).toThrow(/dispatch exploded \(round-42\)/);
  expect(p.matchMedia).toHaveBeenCalledWith('(prefers-reduced-motion: reduce)');
  expect(p.root.animate).not.toHaveBeenCalled(); // reduced-motion: fade skipped on the throwing attempt too
  expect(p.cover.remove).toHaveBeenCalledTimes(1); // removal landed before the dispatch leg threw
  expect(p.dispatched).toEqual([]);
  // Catch-path restore on the reduced branch: prior display reproduced,
  // disabled written back to its prior (false) exactly once by the catch
  // (no neutralization [true] write ever ran on this branch).
  expect(p.cover.style.display).toBe('block');
  expect(p.disabledSets).toEqual([false]);
  expect(p.cover.disabled).toBe(false);
  // Catch re-append (no captured parent on this fake → root.append
  // fallback): concealment restored for the retry.
  expect(p.root.append).toHaveBeenCalledTimes(2);
  expect(p.root.append).toHaveBeenLastCalledWith(p.cover);
  expect(p.getComputedStyle(p.root)).toEqual({ opacity: '0' });
  // Host retry: reduced reveal re-runs (still no fade), removes again,
  // and dispatches exactly once; then it is latched.
  p.reveal();
  expect(p.root.animate).not.toHaveBeenCalled();
  expect(p.cover.remove).toHaveBeenCalledTimes(2);
  expect(p.root.append).toHaveBeenCalledTimes(2); // success path appends nothing
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  p.reveal();
  expect(p.cover.remove).toHaveBeenCalledTimes(2);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-46 #93: cover.remove RE-ENTRANCY — a synchronous reveal from inside cover.remove() gets the in-progress guard (single fade/remove/dispatch), on both motion paths', () => {
  // Leg A — normal (fade) path: re-entry during cover.remove(), the
  // last fallible leg before dispatch (round-36 #26 pinned the
  // matchMedia/getComputedStyle/animate legs; remove was missing).
  {
    const p = page();
    let reentered = false;
    p.cover.remove.mockImplementationOnce(() => {
      reentered = true;
      p.reveal(); // synchronous re-entrant call from inside remove()
    });
    p.reveal();
    expect(reentered).toBe(true); // the re-entry really happened
    expect(p.root.animate).toHaveBeenCalledTimes(1); // inner call started no second fade
    expect(p.cover.remove).toHaveBeenCalledTimes(1); // inner call did not remove again
    expect(p.dispatched).toEqual(['truongpaper:revealed']); // exactly one dispatch (the outer call's)
    p.reveal(); // latched by the outer call
    expect(p.root.animate).toHaveBeenCalledTimes(1);
    expect(p.cover.remove).toHaveBeenCalledTimes(1);
    expect(p.dispatched).toEqual(['truongpaper:revealed']);
  }
  // Leg B — reduced-motion path: same re-entry point, fade skipped.
  {
    const p = page({ reducedMotion: true });
    let reentered = false;
    p.cover.remove.mockImplementationOnce(() => {
      reentered = true;
      p.reveal();
    });
    p.reveal();
    expect(reentered).toBe(true);
    expect(p.root.animate).not.toHaveBeenCalled();
    expect(p.cover.remove).toHaveBeenCalledTimes(1);
    expect(p.dispatched).toEqual(['truongpaper:revealed']);
    p.reveal(); // latched
    expect(p.cover.remove).toHaveBeenCalledTimes(1);
    expect(p.dispatched).toEqual(['truongpaper:revealed']);
  }
});

it('round-49 #93: reveal REENTRANCY during the documentElement READ — the guard is armed BEFORE the root read, so an accessor that re-calls reveal mid-read is turned away (zero animate/remove/dispatch observed at re-entry time); the outer reveal then completes exactly once', () => {
  const p = page({ throwingDocumentElementGetter: true });
  p.documentElementFault.throws = false; // load conceal succeeded; root readable
  let reentered = false;
  let animateAtReentry = -1;
  let dispatchedAtReentry: string[] = [];
  Object.defineProperty(p.document, 'documentElement', {
    configurable: true,
    enumerable: true,
    get() {
      if (!reentered) {
        reentered = true;
        // Mid-read re-entry: the inner call must be a pure no-op HERE
        // (guard already armed) — record the world at that instant.
        p.reveal();
        animateAtReentry = p.root.animate.mock.calls.length;
        dispatchedAtReentry = [...p.dispatched];
      }
      return p.documentElementFault.value;
    },
    set(v: unknown) { p.documentElementFault.value = v; },
  });
  p.reveal();
  expect(reentered).toBe(true);
  // At re-entry time the inner reveal had done NOTHING (no fade, no
  // dispatch yet) — an unarmed-before-read guard would have run the
  // whole inner reveal inside the getter (animate+dispatch = 1 there).
  expect(animateAtReentry).toBe(0);
  expect(dispatchedAtReentry).toEqual([]);
  // The outer reveal then completes exactly once and latches.
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  p.reveal(); // latched: no second fade/dispatch
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-49 #93: methodless-parent re-append fallback (R48 typeof guards present) — a captured parent with NON-FUNCTION insertBefore/append is skipped via typeof checks and falls through to root.insertBefore; success retry appends nothing', () => {
  const p = page({ coverParentRig: true, rootInsertBefore: true });
  expect(p.root.append).toHaveBeenCalledTimes(1); // conceal
  // Replace the rigged parent with a METHODLESS one: non-function
  // members must be skipped by the typeof guards (a truthiness-only
  // branch would call the string/number and throw into the root.append
  // catch instead of taking the root.insertBefore branch).
  (p.cover as unknown as Record<string, unknown>).parentNode = {
    insertBefore: 'not-a-function',
    append: 42,
  };
  armDispatchThrowOnce(p);
  expect(() => p.reveal()).toThrow(/dispatch exploded \(round-42\)/);
  expect(p.rootInsertBefore).toHaveBeenCalledTimes(1);
  expect(p.rootInsertBefore).toHaveBeenCalledWith(p.cover, p.coverNextSibling);
  expect(p.root.append).toHaveBeenCalledTimes(1); // root.append fallback NOT used
  expect(p.getComputedStyle(p.root)).toEqual({ opacity: '0' }); // concealed for retry
  expect(p.dispatched).toEqual([]);
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  expect(p.rootInsertBefore).toHaveBeenCalledTimes(1); // success appends nothing
});


// Round-52 #93: sandbox-global mutation legs — the stage script
// CAPTURES setTimeout/requestAnimationFrame at load (round-50) but
// reads getComputedStyle/Event live per call. Replacing globals on
// the retained sandbox object post-eval must therefore redirect the
// live reads and NEVER the captured handshake natives.
it('round-52 #93: post-eval replaced setTimeout/requestAnimationFrame never redirect the captured handshake natives', () => {
  const p = page();
  let poisonTimerCalls = 0;
  let poisonRafCalls = 0;
  p.sandbox.setTimeout = () => { poisonTimerCalls += 1; throw new Error('poison setTimeout52'); };
  p.sandbox.requestAnimationFrame = () => { poisonRafCalls += 1; throw new Error('poison rAF52'); };
  p.signalReady?.();
  // Both legs armed through the CAPTURED originals.
  expect(poisonTimerCalls).toBe(0);
  expect(poisonRafCalls).toBe(0);
  expect(p.timers).toHaveLength(1);
  expect(p.timers[0].delay).toBe(200);
  expect(p.rafQueue).toHaveLength(1);
  p.fireTimers();
  expect(p.readyHrefSets()).toBe(1); // handshake sent via captured native timer
  p.stepRaf();
  p.stepRaf();
  expect(p.readyHrefSets()).toBe(1); // still exactly once
  expect(poisonTimerCalls).toBe(0);
  expect(poisonRafCalls).toBe(0);
});

it('round-52 #93: post-eval replaced getComputedStyle/Event ARE read live at reveal (fade target + dispatch come from the replacements)', () => {
  const p = page();
  const gcsCalls: unknown[] = [];
  p.sandbox.getComputedStyle = (el: unknown) => { gcsCalls.push(el); return { opacity: '0.77' }; };
  const eventTypes: string[] = [];
  p.sandbox.Event = class {
    constructor(readonly type: string) { eventTypes.push(type); }
  };
  const gcsMockCallsBefore = p.getComputedStyle.mock.calls.length;
  p.reveal();
  expect(gcsCalls.length).toBeGreaterThanOrEqual(1); // replacement consulted
  expect(p.getComputedStyle.mock.calls.length).toBe(gcsMockCallsBefore); // original not consulted by reveal
  expect(p.root.animate).toHaveBeenCalledWith(
    [{ opacity: 0 }, { opacity: '0.77' }],
    { id: 'truongpaper-reveal', duration: 180, easing: 'ease-out' },
  );
  expect(eventTypes).toEqual(['truongpaper:revealed']); // replacement ctor built the dispatch
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-52 #93: missing natives AT LOAD — signalReady throws the first leg error and stays unarmed even after globals are installed post-eval; conceal/reveal unaffected', () => {
  const p = page({ missingNatives: true });
  // Conceal still ran at eval (no timer/native needed for it).
  expect(p.root.append).toHaveBeenCalledTimes(1);
  expect(p.cover.textContent).toBe(':root { opacity: 0 !important; }');
  expect(() => p.signalReady?.()).toThrow('setTimeout unavailable');
  expect(p.readyHrefSets()).toBe(0);
  // Installing globals afterwards does NOT resurrect the captured
  // natives (undefined at load): still throws, installed fns unused.
  let installedTimerCalls = 0;
  let installedRafCalls = 0;
  p.sandbox.setTimeout = () => { installedTimerCalls += 1; return 1; };
  p.sandbox.requestAnimationFrame = () => { installedRafCalls += 1; return 1; };
  expect(() => p.signalReady?.()).toThrow('setTimeout unavailable');
  expect(installedTimerCalls).toBe(0);
  expect(installedRafCalls).toBe(0);
  expect(p.readyHrefSets()).toBe(0);
  // Reveal path needs no natives: full reveal + latch still work.
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-53 #93: stage reveal DOCUMENT/ROOT replacement — the latch is keyed to (document, root) identity: same pair no-ops, a replaced root (same document) reveals again, and a replaced document global reveals again on its new root', () => {
  const p = page();
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  // Same (document, root): latched no-op.
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  // Root replacement under the SAME document: reveals again on the new root.
  const root2 = { append: vi.fn(), animate: vi.fn(() => ({})) };
  p.document.documentElement = root2;
  p.reveal();
  expect(root2.animate).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed', 'truongpaper:revealed']);
  p.reveal(); // latched for the new pair
  expect(root2.animate).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toHaveLength(2);
  // Document replacement (the sandbox global swaps): reveals again on root3.
  const root3 = { append: vi.fn(), animate: vi.fn(() => ({})) };
  p.sandbox.document = { documentElement: root3 };
  p.reveal();
  expect(root3.animate).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed', 'truongpaper:revealed', 'truongpaper:revealed']);
  p.reveal(); // latched for (new document, root3)
  expect(root3.animate).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toHaveLength(3);
});

it('round-53 #93: stage reveal LIVE matchMedia replacement — matchMedia is read per reveal (not captured at load): a post-eval replacement returning reduced-motion skips the fade yet still dispatches, and a throwing replacement propagates unlatched until healed', () => {
  // Phase A — replacement says reduced motion: no fade, still reveals+dispatches.
  {
    const p = page();
    const liveMatchMedia = vi.fn((_query: string) => ({ matches: true }));
    p.sandbox.matchMedia = liveMatchMedia;
    p.reveal();
    expect(liveMatchMedia).toHaveBeenCalledWith('(prefers-reduced-motion: reduce)');
    expect(p.root.animate).not.toHaveBeenCalled(); // fade skipped under reduced motion
    expect(p.cover.remove).toHaveBeenCalledTimes(1);
    expect(p.dispatched).toEqual(['truongpaper:revealed']);
    expect(p.matchMedia).not.toHaveBeenCalled(); // the load-time fake was bypassed
  }
  // Phase B — a THROWING live replacement: propagates, no latch/dispatch;
  // restoring the original lets the retry run the full fade reveal once.
  {
    const p = page();
    p.sandbox.matchMedia = vi.fn(() => { throw new Error('live matchMedia exploded53'); });
    expect(() => p.reveal()).toThrow(/live matchMedia exploded53/);
    expect(p.dispatched).toEqual([]);
    expect(p.cover.remove).not.toHaveBeenCalled();
    p.sandbox.matchMedia = p.matchMedia; // heal to the original (matches=false)
    p.reveal();
    expect(p.root.animate).toHaveBeenCalledTimes(1); // full fade on the retry
    expect(p.dispatched).toEqual(['truongpaper:revealed']);
    p.reveal(); // latched now
    expect(p.root.animate).toHaveBeenCalledTimes(1);
    expect(p.dispatched).toEqual(['truongpaper:revealed']);
  }
});
