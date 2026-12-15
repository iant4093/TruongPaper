(() => {
  // Inject before the project can capture the browser's frame functions.
  const requestFrame = window.requestAnimationFrame.bind(window);
  const cancelFrame = window.cancelAnimationFrame.bind(window);
  // Native idle-callback pair, captured before page code can replace them
  // (looked up on `window` first, then the global object, for harnesses
  // that expose only one). `null` where the platform has no
  // `requestIdleCallback`: the wrap below then flushes queued callbacks
  // through the captured native rAF instead.
  const nativeRequestIdle = (typeof window.requestIdleCallback === 'function'
    ? window.requestIdleCallback.bind(window)
    : (typeof globalThis.requestIdleCallback === 'function'
        ? globalThis.requestIdleCallback.bind(globalThis) : null));
  const nativeCancelIdle = (typeof window.cancelIdleCallback === 'function'
    ? window.cancelIdleCallback.bind(window)
    : (typeof globalThis.cancelIdleCallback === 'function'
        ? globalThis.cancelIdleCallback.bind(globalThis) : null));
  const frames = new Map();
  // Pending `requestIdleCallback` entries (our id -> entry), mirroring
  // `frames` for rAF: scheduled natively while playing, cancelled and
  // kept queued while host-paused, rescheduled at thaw.
  const idleCallbacks = new Map();
  const playingMedia = new Set();
  // Resume intent for DOM media removed (or moved) while host-paused:
  // elements that WERE connected, lost their connection while carrying a
  // deferred/host-paused play, and may be reinserted before the thaw.
  // Keeping the intent here (out of `playingMedia`/`activeMedia`, so the
  // thaw cannot replay a still-detached ghost) lets a reinsertion restore
  // it. Never-connected media (a detached `new Audio()` / library pool
  // voice, disconnected by design) never enters this set — see
  // `everConnectedMedia`/`pruneDetachedMedia` below. Entries are
  // WeakRefs (like `masterContexts` below): parked intent must not keep
  // a removed element alive by itself, and dead refs are pruned on every
  // sweep that walks the set.
  const detachedResumeMedia = new Set();
  function detachedResumeRef(element) {
    return typeof WeakRef === 'function' ? new WeakRef(element) : element;
  }
  function derefDetachedResume(ref) {
    try { return ref && typeof ref.deref === 'function' ? ref.deref() : ref; } catch { return undefined; }
  }
  function liveDetachedResumes() {
    const live = [];
    for (const ref of [...detachedResumeMedia]) {
      const element = derefDetachedResume(ref);
      if (!element) {
        detachedResumeMedia.delete(ref);
        continue;
      }
      live.push(element);
    }
    return live;
  }
  function parkDetachedResume(element) {
    if (!element) return;
    for (const ref of [...detachedResumeMedia]) {
      const live = derefDetachedResume(ref);
      if (!live) {
        detachedResumeMedia.delete(ref);
        continue;
      }
      if (live === element) return;
    }
    detachedResumeMedia.add(detachedResumeRef(element));
  }
  function unparkDetachedResume(element) {
    for (const ref of [...detachedResumeMedia]) {
      if (derefDetachedResume(ref) === element) detachedResumeMedia.delete(ref);
    }
  }
  function hasDetachedResume(element) {
    for (const ref of detachedResumeMedia) {
      if (derefDetachedResume(ref) === element) return true;
    }
    return false;
  }
  // Was-playing park, the sibling of `detachedResumeMedia` above: an
  // element removed (or moved) while actually PLAYING — no deferred/
  // host-paused intent, so it never enters `playingMedia` — used to lose
  // all tracking in `dropRemovedMediaNodes`/`pruneDetachedMedia` and,
  // on a same-batch reinsertion (appendChild move, shadow-tree content
  // included), never re-entered `activeMedia`: every later pause/volume/
  // rate sweep missed it and it sounded through host pauses until the
  // page happened to play/pause it again. Parking the was-playing state
  // here (WeakRefs, same lifetime rules as the resume park) lets the
  // reinsertion restore tracking regardless of any parked resume intent.
  const detachedPlayingMedia = new Set();
  function liveDetachedPlaying() {
    const live = [];
    for (const ref of [...detachedPlayingMedia]) {
      const element = derefDetachedResume(ref);
      if (!element) {
        detachedPlayingMedia.delete(ref);
        continue;
      }
      live.push(element);
    }
    return live;
  }
  function parkDetachedPlaying(element) {
    if (!element) return;
    for (const ref of [...detachedPlayingMedia]) {
      const live = derefDetachedResume(ref);
      if (!live) {
        detachedPlayingMedia.delete(ref);
        continue;
      }
      if (live === element) return;
    }
    detachedPlayingMedia.add(detachedResumeRef(element));
  }
  function unparkDetachedPlaying(element) {
    for (const ref of [...detachedPlayingMedia]) {
      if (derefDetachedResume(ref) === element) detachedPlayingMedia.delete(ref);
    }
  }
  function hasDetachedPlaying(element) {
    for (const ref of detachedPlayingMedia) {
      if (derefDetachedResume(ref) === element) return true;
    }
    return false;
  }
  // Actually playing right now (not merely tracked/deferred): a deferred
  // page play under a host pause is tracked in `activeMedia` but its
  // native `paused` is true, and a page-paused element can still sit in
  // `activeMedia` until its pause event lands — only `paused === false`
  // (and not ended) is a was-playing removal.
  function isActivelyPlaying(element) {
    // Per-read split guards (round-52): one throwing getter must not
    // poison the other read — a throwing `ended` previously read as
    // "not playing" even with `paused === false` (and vice versa),
    // losing the was-playing park. Each unknown reads as not-ended /
    // not-paused (mirroring `pauseMedia`), so the other read decides;
    // readable non-`false` values keep the original strict meaning.
    if (!element) return false;
    let ended = false;
    try { ended = element.ended; } catch {}
    let paused = false;
    try { paused = element.paused; } catch {}
    return ended !== true && paused === false;
  }
  // Elements observed connected at some point (WeakSet: membership only,
  // never iterated; entries die with their elements). This is the line
  // between pool audio (never connected: always keep tracking) and DOM
  // media (was connected, now detached: prune into `detachedResumeMedia`).
  const everConnectedMedia = new WeakSet();
  function noteMediaConnected(element) {
    try { if (element && element.isConnected === true) everConnectedMedia.add(element); } catch {}
  }
  // Drop every form of deferred/carried play intent for an element (the
  // wrapped `pause()` and every resource reset): a page pause/reset wins
  // over both a live `playingMedia` entry and a detached-resume intent.
  // The host's own pauses bypass the wrappers (native pause directly), so
  // they never clear the intent they just recorded.
  //
  // Async-reset generations (round-26): events and observer records carry
  // no creation sequence, so an `emptied`/`<source>`-observer leg cannot
  // tell a stale signal for the OLD resource from a fresh one for the new
  // resource when both land after a same-task `src` swap + `play()`.
  // Tracked per element (WeakMap, so no strong reference is added):
  // `gen` increments on every deferred-intent recording
  // (`recordDeferredPlay`); synchronous resource-reset legs clear the old
  // intent immediately AND open a reset episode (`resetDeferredPlay`):
  // `resetEpisode` increments per synchronous reset, capturing the
  // intent generation (`resetGen`) and host toggle period
  // (`resetToggle`) at that moment. Async legs capture the current
  // episode at detection time (the `emptied` listener, the
  // `<source>`-observer callback/drain — i.e. event/callback time): all
  // legs of the SAME episode (until the source switches again and a
  // new synchronous reset — or an observer-detected pure `<source>`
  // reset with no unhandled synchronous episode preceding it in this
  // toggle period, round-30 — opens the next episode) share one stale
  // budget, deduped by element+episode (`handledResetEpisode`). The
  // first leg of a live episode (same `hostToggleSeq` period) marks
  // the episode handled: if `gen` has advanced since `resetGen`, the
  // current intent was recorded after the reset and is SPARED (the leg
  // is presumed stale for the pre-reset resource); if `gen` is
  // unchanged, the one clear for this reset is deferred to a microtask
  // keyed on `gen` (the synchronous leg already discarded that intent,
  // so this only re-asserts it). Subsequent legs of the handled episode
  // are no-ops — a same-task `emptied` + observer pair for one swap
  // must not let the second leg schedule a clear keyed on the
  // post-reset generation and discard the new intent (round-29; the
  // previous one-shot counter was consumed by the first leg). Async
  // legs without a live episode (no preceding synchronous reset, or
  // the episode's toggle period has passed) keep the deferred-clear
  // path: a microtask rechecking `gen` unchanged since the leg ran —
  // a `play()` recorded after the leg was detected bumps `gen` and
  // survives. Pending async clears are flushed synchronously where
  // intent is consumed (thaw, reattach), so a same-task
  // thaw/reinsertion still observes the clear. Observer legs capture
  // their intent generation at callback/drain ENTRY (`detectionGen`,
  // round-31): same-callback prune/reattach recordings made after
  // detection must not be folded into the episode/token generation at
  // schedule time — post-detection intent is spared by the same
  // `gen` vs `resetGen` rule, and the `<source>` legs are scheduled
  // before any prune/reattach leg of the batch so a reattach flushes
  // the pending clear before it can play a swapped resource. Round-32
  // adds the pure-append stale budget for a play issued after the
  // append but before the callback (see `noteObserverDrain`).
  const mediaIntentStates = new WeakMap();
  const pendingAsyncResetMedia = new Set();
  function mediaIntentState(element) {
    let state = mediaIntentStates.get(element);
    if (!state) {
      state = {
        gen: 0,
        resetEpisode: 0,
        resetGen: -1,
        resetToggle: -1,
        handledResetEpisode: -1,
        pending: null,
        // Synchronous-reset counter (round-32): only `resetDeferredPlay`
        // increments it (observer pure legs increment `resetEpisode`
        // too), so a drain baseline can tell "a sync src/srcObject/load
        // reset landed since the last observer drain" apart from this
        // drain's own observer episode openings.
        syncResetEpisode: 0,
        // Intent generation / sync-reset counter as of the END of the
        // last observer drain that named this element as a record
        // target (round-32, updated in `noteObserverDrain`). -1 = no
        // drain has named this element yet.
        lastObserverDrainGen: -1,
        lastObserverDrainSyncEpisode: -1,
        // Wrapped-`play()` generation (round-50): incremented ONLY by
        // the capture-sources recording in the wrapped `play()`
        // (`recordDeferredPlay(element, true, ...)`), never by the
        // other `recordDeferredPlay` callers (host pause, reattach).
        // The pure-append stale-budget spare keys off this counter's
        // advance since the last drain baseline
        // (`lastObserverDrainPlayGen`, -1 = no drain baseline yet)
        // instead of `gen`: every non-play recording re-stamps the
        // same intent (host-pause sweep, detach reattach) whether or
        // not a `play()` was ever issued after the append, so a `gen`
        // advance alone was no evidence of post-append play intent
        // and wrongly spared pre-append intent a pure append should
        // have cleared.
        playGen: 0,
        lastObserverDrainPlayGen: -1,
        // Play-time `<source>` snapshot (round-33, item 2): the direct
        // `<source>` children present when the CURRENT intent was
        // recorded by the wrapped `play()` (`lastPlayGen` == that
        // recording's generation), or null when the current recording
        // did not capture one. A pure-append leg for a node in this
        // snapshot was appended BEFORE that play, so the play is
        // post-append intent the stale budget spares — covering the
        // never-drained element the drain baseline cannot reach.
        // Removal mirror (round-45): a removed node ABSENT from a
        // non-empty snapshot was already gone at that play, so the
        // play is post-removal intent the fingerprint spare spares.
        lastPlayGen: -1,
        lastPlaySources: null,
        // Ended-deferred restart (round-45): the current deferred
        // intent was recorded by a wrapped `play()` issued while the
        // element was `ended`, so at thaw it must seek to 0 and play
        // (restart) instead of being skipped as spent ended media.
        // Set only by that deferred-play recording; every other
        // recording (host pause) and every clear resets it. The one
        // exception is a reattach recording (round-46), which
        // preserves the parked flag instead of resetting it.
        endedDeferredRestart: false,
      };
      mediaIntentStates.set(element, state);
    }
    return state;
  }
  function enqueueTaskMicrotask(fn) {
    try {
      if (typeof queueMicrotask === 'function') { queueMicrotask(fn); return; }
    } catch {}
    try { Promise.resolve().then(fn); } catch {}
  }
  // Direct `<source>` children of a media element right now, for the
  // play-time snapshot above: the child list plus the 'source' query,
  // filtered to direct parentage wherever the node exposes a parent
  // (a parentless fake node found via the child list still counts).
  function collectPlaySourceNodes(element) {
    const nodes = new Set();
    const consider = (node) => {
      try {
        if (!node || (typeof node !== 'object' && typeof node !== 'function')) return;
        const isSource = (typeof HTMLSourceElement !== 'undefined' && node instanceof HTMLSourceElement)
          || node.tagName === 'SOURCE' || node.localName === 'source' || node.nodeName === 'SOURCE';
        if (!isSource) return;
        let parent = null;
        try { parent = node.parentNode ?? node.parentElement ?? null; } catch {}
        if (parent && parent !== element) return;
        nodes.add(node);
      } catch {}
    };
    try {
      const kids = element.children ?? element.childNodes;
      if (kids) for (const kid of kids) consider(kid);
    } catch {}
    try {
      const found = element.querySelectorAll?.('source');
      if (found) for (const node of found) consider(node);
    } catch {}
    return nodes;
  }
  // `captureSources` (round-33, item 2): only the wrapped `play()`
  // deferred branch captures the play-time `<source>` snapshot; every
  // other recording (reattach, host pause) clears it, so the
  // fingerprint spare can never fire for intent recorded without a
  // play (the drain baseline remains the fallback for those).
  function recordDeferredPlay(element, captureSources = false, restartIfEnded = false) {
    const state = mediaIntentState(element);
    state.gen += 1;
    // Each recording supersedes the previous intent generation
    // (round-45): only a deferred `play()` recorded while ended
    // (the wrapped-play caller passes `restartIfEnded`) carries the
    // ended-restart intent into the thaw.
    state.endedDeferredRestart = !!restartIfEnded;
    if (captureSources) {
      // A wrapped `play()` actually happened (round-50): advance the
      // play-only generation the pure-append stale budget keys off,
      // even if the source snapshot below then fails to collect.
      state.playGen = (state.playGen || 0) + 1;
      try {
        state.lastPlaySources = collectPlaySourceNodes(element);
        state.lastPlayGen = state.gen;
      } catch {
        state.lastPlaySources = null;
        state.lastPlayGen = -1;
      }
    } else {
      state.lastPlaySources = null;
      state.lastPlayGen = -1;
    }
    playingMedia.add(element);
  }
  function clearDeferredPlay(element) {
    // A withdrawn intent (reset/page pause) withdraws its
    // ended-restart flag with it (round-45).
    try {
      const state = mediaIntentStates.get(element);
      if (state) state.endedDeferredRestart = false;
    } catch {}
    playingMedia.delete(element);
    unparkDetachedResume(element);
    // A page pause/resource reset also withdraws a was-playing park:
    // a later reinsertion must not resurrect playback the page stopped
    // while the element was detached.
    unparkDetachedPlaying(element);
    // Round-26: an already-paused element's page pause/reset never fires
    // a `pause` event, so the listener leg above cannot drop it from the
    // strong `activeMedia` set — every later sweep would keep reaching
    // a dead element. Drop it here too when it has no playing state
    // (mirrors the `ended`/`pause`-event leg in the listener below).
    // Per-read split guards (round-52, twin of `isActivelyPlaying`):
    // a throwing `paused` getter previously skipped the `ended` read
    // (and vice versa), leaving a dead element in `activeMedia` for
    // every later sweep. Each unknown reads as false, so the other
    // read still drops it.
    let pausedNow = false;
    try { pausedNow = !!element.paused; } catch {}
    let endedNow = false;
    try { endedNow = !!element.ended; } catch {}
    if (pausedNow || endedNow) activeMedia.delete(element);
  }
  // Synchronous resource-reset legs: clear now, and open the reset
  // episode an async `emptied`/observer signal for the old resource
  // belongs to (see the generation note above). A later source swap
  // increments `resetEpisode` again, starting a fresh episode whose
  // legs get their own share of the stale budget.
  function resetDeferredPlay(element) {
    const state = mediaIntentState(element);
    state.resetEpisode += 1;
    state.syncResetEpisode += 1;
    state.resetGen = state.gen;
    state.resetToggle = hostToggleSeq;
    clearDeferredPlay(element);
  }
  // Intent generation captured at observer-callback ENTRY (round-31):
  // the batch's prune/reattach legs run inside the same callback and can
  // record deferred intent (`recordDeferredPlay` in reattach/`pauseMedia`)
  // AFTER detection but BEFORE the `<source>` leg for a record was
  // scheduled. Keying the observer episode/token on the generation at
  // schedule time would fold those post-detection recordings into the
  // clear — discarding intent recorded after the reset was detected,
  // which the synchronous-leg analog spares via `resetGen`. The entry
  // snapshot (per target element) is passed as `detectionGen` below.
  function observerDetectionGens(records) {
    const gens = new Map();
    try {
      for (const record of records ?? []) {
        const target = record?.target;
        if (!target || (typeof target !== 'object' && typeof target !== 'function')) continue;
        if (!gens.has(target)) gens.set(target, mediaIntentStates.get(target)?.gen ?? 0);
      }
    } catch {}
    return gens;
  }
  // The `<source>`-reset legs for a whole observer batch (round-31):
  // scheduled FIRST, before any prune/reattach leg of the same batch
  // (see the callback/drain call sites). A same-batch reinsertion whose
  // element also swapped a `<source>` must not be reattached+played
  // (natively, when unpaused) by the prune leg and only THEN have its
  // intent cleared by this leg — the clear drops the intent, not the
  // native playback already started. Scheduling first means the
  // reattach's `flushAsyncResetClear` lands the clear (and withdraws
  // the park it targets) before any play.
  // End-of-drain baseline for the pure-append stale budget (round-32,
  // item 2): a MutationObserver record carries no intent generation,
  // so a `play()` issued after a `<source>` append but before the
  // observer callback runs (a microtask after the appending task) is
  // indistinguishable from a pre-append play by generation alone —
  // both are already folded into `detectionGen` at callback entry.
  // The stale-budget approximation: remember the intent generation (and
  // sync-reset counter) as of the end of the last drain that NAMED the
  // element as a record target; an observer pure leg then spares the
  // intent when the play generation advanced since that baseline and no
  // synchronous reset landed in between (any wrapped `play()` since the
  // last drain is assumed post-append — round-50: keyed on `playGen`,
  // NOT `gen`, so a non-play `recordDeferredPlay` re-stamp (host pause,
  // reattach) advancing `gen` alone no longer spares). A legit
  // pre-append intent recorded before the last drain has
  // `playGen == lastObserverDrainPlayGen` and is cleared as before;
  // an element no drain has named yet (`-1`) keeps the pre-round-32
  // detection-generation behavior from THIS spare — round-33 item 2
  // adds the play-time fingerprint spare for that case (a wrapped
  // `play()` that already saw the appended node as a child). Existing
  // intent states only — a drain must not mint state (and a baseline)
  // for never-played media.
  function noteObserverDrain(records) {
    try {
      for (const record of records ?? []) {
        const target = record?.target;
        if (!target || (typeof target !== 'object' && typeof target !== 'function')) continue;
        const state = mediaIntentStates.get(target);
        if (!state) continue;
        state.lastObserverDrainGen = state.gen;
        state.lastObserverDrainPlayGen = state.playGen || 0;
        state.lastObserverDrainSyncEpisode = state.syncResetEpisode;
      }
    } catch {}
  }
  // Records whose `<source>`-reset legs already ran (round-32, item 1):
  // the prune drain now schedules them at BOTH the prune entry (before
  // its reattach backstop) and the drain batch start, and a second
  // scheduling of the same record object must be a no-op (it would
  // open a spurious extra episode and re-key the pending clear).
  const sourceResetProcessedRecords = new WeakSet();
  function processSourceResetRecords(records, detectionGens) {
    if (typeof HTMLSourceElement === 'undefined') return;
    try {
      for (const record of records ?? []) {
        // Per-record guard (round-44): a throwing record (hostile
        // `target`/`addedNodes`/`removedNodes` getter, a leg that
        // throws midway) skips only THIS record instead of aborting
        // the whole batch — the caller's batch-wide catch would
        // otherwise lose every later record's `<source>`-reset legs.
        // The record stays unmarked (marking is after the legs, inside
        // the try), so a drain retry reprocesses it, as before.
        try {
          const trackable = record && (typeof record === 'object' || typeof record === 'function');
          if (trackable && sourceResetProcessedRecords.has(record)) continue;
          if (record.target instanceof HTMLMediaElement) {
            // Added-node legs may take the pure-append stale budget
            // (round-32, item 2); removal legs never take that budget
            // — a removal discards the intent keyed at detection, as
            // before — but a removal leg may take the play-time
            // fingerprint spare (round-45, mirroring the append leg):
            // a `play()` recorded after the removal has the removed
            // node absent from its snapshot (with other sources still
            // present as positive snapshot evidence).
            for (const node of record.addedNodes ?? []) {
              if (node instanceof HTMLSourceElement) {
                scheduleAsyncResetClear(record.target, true, detectionGens?.get(record.target), true, node);
                // Map-form resets on this (possibly newly inserted) source
                // child must clear its parent media too (see wrapSourceAttrMap).
                wrapSourceAttrMap(node, record.target);
              }
            }
            for (const node of record.removedNodes ?? []) {
              if (node instanceof HTMLSourceElement) {
                scheduleAsyncResetClear(record.target, true, detectionGens?.get(record.target), false, null, node);
                wrapSourceAttrMap(node, record.target);
              }
            }
          }
          // Mark AFTER the legs complete (round-33, item 7): a leg that
          // throws midway leaves the record unmarked, so a drain retry
          // reprocesses it instead of skipping a half-run reset forever.
          if (trackable) sourceResetProcessedRecords.add(record);
        } catch { continue; }
      }
    } catch {}
  }
  function scheduleAsyncResetClear(element, observerDetected, detectionGen, staleBudgetSpare, appendedSourceNode, removedSourceNode) {
    if (!element) return;
    const state = mediaIntentState(element);
    // Episode captured at detection time (this call runs in the
    // `emptied` listener / observer callback / observer drain, so the
    // capture is the event time for every leg).
    let episode = state.resetEpisode;
    const liveEpisode = episode > 0 && state.resetToggle === hostToggleSeq;
    if (observerDetected && (!liveEpisode || state.handledResetEpisode === episode)) {
      // Observer-detected pure `<source>` add/remove (round-30): no
      // unhandled synchronous reset in this toggle period precedes it
      // (there is no live episode, or the live episode's async leg
      // already landed and marked it handled), so this detection is an
      // INDEPENDENT reset, not another leg of the earlier sync swap.
      // Open a fresh episode stamped with the current intent
      // generation/toggle and mark it handled, then fall through to
      // the single deferred clear below keyed on that generation —
      // the paired `emptied` for this swap then dedupes against the
      // new handled episode instead of being swallowed by the old
      // one (which left the post-sync intent to replay the swapped
      // source at thaw). An observer leg that arrives while a sync
      // episode is still UNHANDLED takes the live-episode path below
      // instead (it is a leg of that sync reset: spare-or-clear by
      // `gen` vs `resetGen`, exactly as before).
      state.resetEpisode += 1;
      episode = state.resetEpisode;
      // Stamp the episode with the generation AT DETECTION (observer
      // callback/drain entry, captured by the caller), not the
      // generation at this schedule point (round-31): intent recorded
      // after detection — a `play()` issued after the callback ran, or
      // a recording made by a same-callback leg — bumps `gen` past
      // `resetGen` and is SPARED below, exactly like the synchronous
      // `src`-setter analog; keying on the schedule-time generation
      // folded those post-detection recordings into the clear and the
      // thaw never played the new source.
      state.resetGen = detectionGen !== undefined ? detectionGen : state.gen;
      state.resetToggle = hostToggleSeq;
      state.handledResetEpisode = episode;
      if (detectionGen !== undefined && state.gen !== detectionGen) return;
      // Pure append+play stale budget (round-32, item 2; see
      // `noteObserverDrain`): `gen == detectionGen` here, but the play
      // that produced the current intent may have been issued AFTER
      // the `<source>` append in the same task, before this observer
      // callback ran — `detectionGen` (callback entry) already
      // includes it, so the deferred clear below would wrongly drop a
      // post-append intent. Spare when the PLAY generation advanced
      // since the last drain that named this element AND no synchronous
      // reset landed since that drain: the sync counter is what keeps
      // a handled-sync-then-observer swap clearing (its post-sync play
      // advanced `playGen` too, but a sync reset intervened, and the
      // append it discards is the one after that play). Round-50: the
      // advance tested is `playGen` (wrapped `play()` recordings
      // only), not `gen` — a non-play `recordDeferredPlay` re-stamp
      // (host pause / reattach recording the same pre-append intent
      // again after the append) advances `gen` without any play
      // having been issued after the append, and must not spare a
      // pure append. The episode opened+handled above still dedupes
      // the paired `emptied`.
      if (staleBudgetSpare && detectionGen !== undefined
          && state.lastObserverDrainPlayGen >= 0
          && (state.playGen || 0) > state.lastObserverDrainPlayGen
          && state.syncResetEpisode === state.lastObserverDrainSyncEpisode) {
        // Mirror the fingerprint spare below (round-43): the spare covers
        // this intent whichever leg scheduled it, so cancel a pending
        // async-reset clear keyed on the same generation instead of
        // letting an earlier leg's deferred clear drop it anyway.
        if (state.pending && state.pending.gen === state.gen) {
          state.pending = null;
          pendingAsyncResetMedia.delete(element);
        }
        return;
      }
      // Play-time fingerprint spare (round-33, item 2): the current
      // intent was recorded by a wrapped `play()` that already saw
      // THIS appended source as a child, so the play is post-append
      // even when no drain baseline exists yet (`lastObserverDrainGen`
      // -1: the baseline check above cannot spare the first-ever
      // append+play). A play recorded before the append cannot have
      // the node in its snapshot. Cancel a pending clear an earlier
      // leg of this batch keyed on the same generation: the spare
      // decision covers the intent, whichever leg scheduled it.
      // Removal mirror (round-45): a `play()` recorded after THIS
      // source was removed cannot have the removed node in its
      // snapshot, so the play is post-removal intent for the
      // remaining sources. Positive evidence is required, mirroring
      // the append leg's empty-snapshot control: the snapshot must
      // name at least one (other) source — an empty/null snapshot
      // proves nothing about the removed node (the play may precede
      // the removal, with the node simply never enumerated) and
      // never spares. Removal legs do not take the stale-budget
      // spare above, only this fingerprint.
      if (state.lastPlayGen === state.gen && state.lastPlaySources
          && ((staleBudgetSpare && appendedSourceNode
                && state.lastPlaySources.has(appendedSourceNode))
              || (removedSourceNode && state.lastPlaySources.size > 0
                && !state.lastPlaySources.has(removedSourceNode)))) {
        if (state.pending && state.pending.gen === state.gen) {
          state.pending = null;
          pendingAsyncResetMedia.delete(element);
        }
        return;
      }
    } else if (liveEpisode) {
      // Dedupe by element+episode: only the first async leg of this
      // reset acts (spare or schedule the single clear below);
      // subsequent legs of the same reset are no-ops, however many
      // legs the swap produced (`emptied` + `<source>` observer …)
      // and whenever a post-reset `play()` landed between them.
      if (state.handledResetEpisode === episode) return;
      state.handledResetEpisode = episode;
      if (state.gen !== state.resetGen) {
        // Intent recorded AFTER this reset (`gen` advanced since the
        // episode opened): presumed stale for the pre-reset resource —
        // the synchronous leg already cleared that intent; spare the
        // new one.
        return;
      }
      // No post-reset intent yet: fall through to the single deferred
      // clear keyed on the current `gen` (a `play()` recorded after
      // this leg bumps `gen` and survives it, as before).
    }
    // Deferred clear keyed on the DETECTION generation for observer
    // legs (see above): a `play()` recorded after detection bumps
    // `gen` past it and survives the microtask/flush recheck.
    const gen = observerDetected && detectionGen !== undefined ? detectionGen : state.gen;
    if (state.pending && state.pending.gen === gen) return;
    const token = { gen, episode };
    state.pending = token;
    pendingAsyncResetMedia.add(element);
    enqueueTaskMicrotask(() => {
      if (state.pending !== token) return;
      state.pending = null;
      pendingAsyncResetMedia.delete(element);
      if (state.gen === gen) clearDeferredPlay(element);
    });
  }
  function flushAsyncResetClear(element) {
    const state = mediaIntentStates.get(element);
    if (!state || !state.pending) return;
    const token = state.pending;
    state.pending = null;
    pendingAsyncResetMedia.delete(element);
    if (state.gen === token.gen) clearDeferredPlay(element);
  }
  function flushAllAsyncResetClears() {
    for (const element of [...pendingAsyncResetMedia]) flushAsyncResetClear(element);
  }
  // Attribute-presence probes for the no-op remove/toggle wraps below
  // (round-30): a spec no-op — `removeAttribute` for an absent attribute,
  // or `toggleAttribute` whose `force` already matches current
  // presence — performs no resource reset, so it must not discard a
  // deferred play (the wraps call `resetDeferredPlay` only when the
  // native call will actually change attribute state). Presence is
  // probed through whatever surface the element exposes
  // (`hasAttributeNS`/`hasAttribute` first, then the `getAttribute`
  // forms); a foreign-namespace attribute no surface can report (an
  // engine/fake without the NS getters) is assumed present, preserving
  // the previous clear for that undetectable case.
  function attributePresence(element, name, namespace, useNamespace) {
    try {
      if (!element) return true;
      if (useNamespace) {
        if (typeof element.hasAttributeNS === 'function') {
          return !!element.hasAttributeNS(namespace, name);
        }
        if (typeof element.getAttributeNS === 'function') {
          return element.getAttributeNS(namespace, name) != null;
        }
        if (namespace) return true; // foreign NS, undetectable here
      } else if (typeof element.hasAttribute === 'function') {
        return !!element.hasAttribute(name);
      }
      if (typeof element.getAttribute === 'function') {
        return element.getAttribute(name) != null;
      }
      if (typeof element.hasAttribute === 'function') {
        return !!element.hasAttribute(name);
      }
    } catch {}
    return true;
  }
  function attributeRemovalChanges(element, name, namespace, useNamespace) {
    return attributePresence(element, name, namespace, useNamespace);
  }
  // Presence probe for the `removeAttributeNodeNS` wraps (round-32,
  // item 3): unlike `removeAttributeNS` (a silent no-op when absent),
  // `removeAttributeNodeNS` THROWS when no such node is associated —
  // an unconditional pre-native clear discarded the deferred play for
  // a removal that changed nothing (and then threw anyway). Probe
  // node presence directly (`getAttributeNodeNS` null check) where
  // the engine exposes it; engines/fakes without it fall back to the
  // `attributeRemovalChanges` NS probe above.
  function attributeNodeRemovalChanges(element, namespace, name) {
    try {
      if (element && typeof element.getAttributeNodeNS === 'function') {
        return element.getAttributeNodeNS(namespace, name) != null;
      }
    } catch {}
    return attributeRemovalChanges(element, name, namespace, true);
  }
  function attributeToggleChanges(element, name, force) {
    if (force === undefined) return true; // a bare toggle always flips
    return Boolean(force) !== attributePresence(element, name, null, false);
  }
  const runningAnimations = new Set();
  // Pause-generation stamps (round-56, mirroring the suspended-context
  // stamps above): every host-pause recording of an animation
  // advances its stamp. The thaw captures the stamp before replaying
  // an animation and drops its record only if unchanged — a re-pause
  // landing while `play()` ran re-recorded the animation (new
  // stamp), and the stale replay must not delete that fresh record
  // (the old unconditional `runningAnimations.clear()` at thaw end
  // wiped it along with records for animations added mid-thaw).
  const runningAnimationGenerations = new WeakMap();
  let nextAnimationPauseGeneration = 0;
  function animationPauseGenerationOf(animation) {
    try { return runningAnimationGenerations.get(animation); } catch { return undefined; }
  }
  function stampAnimationPause(animation) {
    try { runningAnimationGenerations.set(animation, ++nextAnimationPauseGeneration); } catch {}
  }
  const activeMedia = new Set();
  const trackedMedia = new WeakSet();
  const mediaLevels = new WeakMap();
  const routedMedia = new WeakSet();
  // WeakMap so a dropped AudioContext's master is garbage-collectable
  // (closed contexts are deleted explicitly below); the companion Set exists
  // only so the volume/pause sweeps can iterate live ones. Its entries are
  // WeakRef(context) where WeakRef is available (the context itself), so a
  // context whose close statechange is missed does not stay alive (and its
  // master reachable) on this set alone; dead/closed refs are pruned on
  // every sweep.
  const masterNodes = new WeakMap();
  const masterContexts = new Set();
  function masterContextRef(context) {
    return typeof WeakRef === 'function' ? new WeakRef(context) : context;
  }
  function derefMasterContext(ref) {
    try { return ref && typeof ref.deref === 'function' ? ref.deref() : ref; } catch { return undefined; }
  }
  // A context with a throwing `state` getter must not abort collection
  // sweeps: treat it as closed (prune/skip) rather than propagating.
  function contextIsClosed(context) {
    try { return context.state === 'closed'; } catch { return true; }
  }
  // Live (non-closed) master contexts from `masterContexts`, pruning dead
  // WeakRefs and closed contexts (and their master nodes) as a side effect.
  function liveMasterContexts() {
    const live = [];
    for (const ref of [...masterContexts]) {
      const context = derefMasterContext(ref);
      if (!context) {
        masterContexts.delete(ref);
        continue;
      }
      // Per-ref guard (round-37 + round-51): a throwing `state` getter
      // reads UNKNOWN = not closed, so this context stays in the live
      // list for this sweep (mirroring `liveAllContexts` above): the
      // sweep's own guarded reads then treat unknown as running and
      // still suspend/sync it, instead of skipping it while it may in
      // fact be sounding. Kept tracked either way — unreadable is not
      // closed — and the collection never aborts for later refs.
      let closed;
      try { closed = context.state === 'closed'; } catch { closed = false; }
      if (closed) {
        masterContexts.delete(ref);
        masterNodes.delete(context);
        continue;
      }
      live.push(context);
    }
    return live;
  }
  // Suspended-by-the-preload contexts, held as WeakRefs (like
  // `masterContexts` above): a strong Set kept every paused context alive
  // until the next prune sweep, including closed/dropped ones. Dead and
  // closed refs are pruned on every sweep and at resume time.
  const suspendedContexts = new Set();
  // Suspend-generation stamps (round-54): every host-suspend recording
  // (`addSuspendedContext`, including a dedupe hit on an
  // already-recorded context) advances the context's stamp. The thaw
  // captures the stamp before `resume()` and drops the host-suspended
  // record on success ONLY if the stamp is unchanged — a re-pause that
  // landed while the resume promise was pending re-recorded the
  // context (new stamp), and the stale success must not delete that
  // fresh record (the next thaw would then never resume it).
  const suspendedContextGenerations = new WeakMap();
  let nextSuspendGeneration = 0;
  function suspendGenerationOf(context) {
    try { return suspendedContextGenerations.get(context); } catch { return undefined; }
  }
  function addSuspendedContext(context) {
    try { suspendedContextGenerations.set(context, ++nextSuspendGeneration); } catch {}
    // Dedupe by dereferenced identity: the same context reaches here from
    // several paths (ctor wrap, connect wrap, pause sweep) and each call
    // used to push a fresh WeakRef, accumulating duplicates per context.
    for (const ref of [...suspendedContexts]) {
      const live = derefMasterContext(ref);
      if (!live) {
        suspendedContexts.delete(ref);
        continue;
      }
      if (live === context) return;
      // Guarded prune (round-37): a throwing `state` getter on a
      // sibling ref skips only that ref here, never this dedupe/add.
      try {
        if (live.state === 'closed') suspendedContexts.delete(ref);
      } catch {}
    }
    suspendedContexts.add(masterContextRef(context));
  }
  function liveSuspendedContexts() {
    const live = [];
    for (const ref of [...suspendedContexts]) {
      const context = derefMasterContext(ref);
      if (!context) {
        suspendedContexts.delete(ref);
        continue;
      }
      // Per-ref guard (round-37 + round-51): see `liveMasterContexts`
      // — unknown (throwing) state reads as not closed, so the context
      // stays in the live list for the thaw sweep instead of being
      // skipped (and then dropped by the sweep's set clear) while it
      // may still be suspended.
      let closed;
      try { closed = context.state === 'closed'; } catch { closed = false; }
      if (closed) {
        suspendedContexts.delete(ref);
        continue;
      }
      live.push(context);
    }
    return live;
  }
  // Contexts the PAGE suspended while the host was paused (`suspend()` wrap
  // below): the host thaw resumes only its own suspended set, so these
  // stay suspended until the page resumes them itself. A page `resume()`
  // while paused clears the record (intent: running at thaw, deferred —
  // see the resume wrap).
  const pageSuspendedContexts = new Set();
  function addPageSuspendedContext(context) {
    for (const ref of [...pageSuspendedContexts]) {
      const live = derefMasterContext(ref);
      if (!live) {
        pageSuspendedContexts.delete(ref);
        continue;
      }
      if (live === context) return;
      // Guarded prune (round-37): see `addSuspendedContext`.
      try {
        if (live.state === 'closed') pageSuspendedContexts.delete(ref);
      } catch {}
    }
    pageSuspendedContexts.add(masterContextRef(context));
  }
  function removePageSuspendedContext(context) {
    for (const ref of [...pageSuspendedContexts]) {
      if (derefMasterContext(ref) === context) pageSuspendedContexts.delete(ref);
    }
  }
  // Drop a context's host-suspended record (the thaw's per-context
  // success leg, round-53): refs are WeakRefs (or the context itself
  // without WeakRef), so removal is by dereferenced identity, like
  // `removePageSuspendedContext` above.
  function removeSuspendedContext(context) {
    for (const ref of [...suspendedContexts]) {
      if (derefMasterContext(ref) === context) suspendedContexts.delete(ref);
    }
  }
  // Whether the host-suspended set currently holds this context
  // (round-56): records are retained until a thaw resume settles, so
  // presence also marks a context whose resume is still in flight
  // (its `state` still reads suspended) or whose last resume failed.
  function isSuspendedContext(context) {
    for (const ref of suspendedContexts) {
      if (derefMasterContext(ref) === context) return true;
    }
    return false;
  }
  function isPageSuspendedContext(context) {
    for (const ref of pageSuspendedContexts) {
      if (derefMasterContext(ref) === context) return true;
    }
    return false;
  }
  // Internal token for host-initiated suspends: the `suspend()` wrap below
  // records PAGE suspends only. Without it, the host's own suspends (ctor
  // wrap, connect wrap, pause sweep — all while `paused`) were recorded as
  // page suspends, and the thaw then skipped resuming those contexts
  // forever. Contexts without a `suspend` (OfflineAudioContext) resolve
  // immediately instead of throwing into the caller's sweep.
  let hostSuspending = false;
  function callHostSuspend(context) {
    if (!context || typeof context.suspend !== 'function') return Promise.resolve();
    // Save/restore the previous token (round-44, mirroring the SMIL
    // `callHostPauseAnimations` twin): a nested host suspend (a page
    // `suspend()` implementation that reentrantly suspends another
    // context through the host path) must not clear the outer call's
    // token on its way out — the outer suspend's remaining page-visible
    // leg would then be misclassified as a page suspend.
    const previous = hostSuspending;
    hostSuspending = true;
    try { return context.suspend(); } finally { hostSuspending = previous; }
  }
  // Every AudioContext ever constructed (or observed through a node's
  // `context`), WeakRef'd like masterContexts: the pause sweep suspends
  // ALL tracked contexts, not only the destination-connected ones in
  // `masterContexts` — a never-connected (or not-yet-connected) context
  // left running advances its clock and starts sounding the moment the
  // page connects it, mid-pause.
  const allContexts = new Set();
  function trackContext(context) {
    if (!context) return;
    for (const ref of [...allContexts]) {
      const live = derefMasterContext(ref);
      if (!live) {
        allContexts.delete(ref);
        continue;
      }
      if (live === context) return;
      // Guarded prune (round-37): see `addSuspendedContext`.
      try {
        if (live.state === 'closed') allContexts.delete(ref);
      } catch {}
    }
    allContexts.add(masterContextRef(context));
  }
  function liveAllContexts() {
    const live = [];
    for (const ref of [...allContexts]) {
      const context = derefMasterContext(ref);
      if (!context) {
        allContexts.delete(ref);
        continue;
      }
      // Per-ref guard (round-37 + round-50): a throwing `state` getter
      // reads UNKNOWN = not closed, so this context stays in the live
      // list for this sweep (the pause loop's own guarded read then
      // treats unknown as running and suspends it), and the collection
      // itself never throws first — every later context is still
      // reached.
      let closed;
      try { closed = context.state === 'closed'; } catch { closed = false; }
      if (closed) {
        allContexts.delete(ref);
        masterNodes.delete(context);
        continue;
      }
      live.push(context);
    }
    return live;
  }
  // Open shadow roots wired below, held strongly so `collectAnimations` can
  // walk their animations (a WeakSet cannot be iterated). Bounded by the
  // page's own shadow roots, and pruned (below) as soon as a root's host
  // leaves the document, so removed trees do not accumulate here.
  const wiredShadowRoots = new Set();
  // Per-root shadow handlers (stable refs): the prune path removes exactly
  // these listeners from a pruned root, instead of leaving anonymous
  // closures wired on a root the scan may later re-wire (duplicates) or the
  // page keeps alive after the root left the document.
  const wiredShadowHandlers = new WeakMap();
  // ShadowRoot -> its host element, so a root can be pruned when the host is
  // no longer contained in the document (shadow roots have no
  // disconnectedCallback of their own).
  const wiredShadowHosts = new WeakMap();
  // Host -> shadow root for roots wired through the attachShadow wrap.
  // Closed roots are unreachable via `host.shadowRoot`, so the scan needs
  // this registry to find (and re-wire after prune) a closed root when the
  // host is re-inserted. WeakMap: entries die with their hosts, and prune
  // deliberately keeps the mapping so re-insertion can rewire.
  const closedShadowRoots = new WeakMap();
  // Elements already scanned for shadow roots. Hoisted to preload scope
  // (instead of living in the observer block) so the prune path can delete a
  // disconnected host's mark: a re-inserted host must be scanned again to
  // re-wire its (pruned) shadow root.
  const scannedNodes = new WeakSet();
  let masterVolume = 0;
  // Last adjustments object handed to `__truongpaper_apply_web_adjustments`
  // (replayed onto subframes inserted/navigated after it landed), and the
  // iframe elements already wired for insertion sync (below).
  let lastAdjustments = null;
  const syncedSubframes = new WeakSet();
  let nextId = 0;
  let nextIdleId = 0;
  let paused = false;
  // Host pause/thaw period counter (incremented on every accepted
  // `__truongpaper_set_paused` toggle): bounds the stale-async-reset
  // budget in `mediaIntentState` above to the period its synchronous
  // reset leg ran in.
  let hostToggleSeq = 0;
  // Host controls below are token-gated: the token lives only in this closure and is handed
  // over by the backend so wallpaper script naming `__truongpaper_set_paused(false)` etc.
  // cannot drive them. The setter and the controls are defined non-writable/
  // non-configurable, so a page script cannot overwrite the properties (assignment fails
  // silently in sloppy mode / throws in strict mode), and the setter accepts a token only
  // once (first set wins, then it is locked).
  // Delivery: the backend prepends `window.__truongpaper_injected_host_token = <token>`
  // to this very init script, so the token is consumed (and the global deleted) during
  // preload init — before any page script runs — and the setter starts out locked to
  // the backend token. Page code therefore never sees the token and cannot win the
  // first-set race. Residual: if that injection is absent (foreign/old host), the
  // load-finish setter eval is the fallback and the old race reopens (a page calling
  // the setter with its own token first locks the backend out — it only loses its own
  // handshake). The threat model is accidental/self-service defeat by the wallpaper's
  // own code, not a malicious page: the page is the wallpaper.
  let hostToken = null;
  let hostTokenLocked = false;
  try {
    const injected = window.__truongpaper_injected_host_token;
    if (typeof injected === 'string' && injected) { hostToken = injected; hostTokenLocked = true; }
    delete window.__truongpaper_injected_host_token;
  } catch {}
  const setHostToken = (token) => {
    if (hostTokenLocked) return;
    if (typeof token === 'string' && token) { hostToken = token; hostTokenLocked = true; }
  };
  try {
    Object.defineProperty(window, '__truongpaper_set_host_token', {
      configurable: false, writable: false, enumerable: false,
      value: setHostToken,
    });
  } catch {}
  function defineHostControl(name, fn) {
    try {
      Object.defineProperty(window, name, { configurable: false, writable: false, enumerable: false, value: fn });
    } catch {
      window[name] = fn;
    }
    return fn;
  }

  // Preserve the wallpaper's own mix. Multiply media levels and Web Audio's
  // final output by the user's master level instead of replacing the mix.
  const media = HTMLMediaElement.prototype;
  let volume = null;
  try { volume = Object.getOwnPropertyDescriptor(media, 'volume'); } catch {}
  function syncMedia(element) {
    if (!volume || typeof volume.get !== 'function' || typeof volume.set !== 'function') return;
    // Guarded accessors (round-43): a throwing native `volume` getter (or
    // setter) for this element must not escape into track/play paths or
    // abort a sweep — the sync is simply skipped for this element and a
    // later sweep retries (no level is recorded off a throwing read).
    try {
      if (!mediaLevels.has(element)) mediaLevels.set(element, volume.get.call(element));
      const level = mediaLevels.get(element) * (routedMedia.has(element) ? 1 : masterVolume);
      if (volume.get.call(element) !== level) volume.set.call(element, level);
    } catch {}
  }
  // Configurable check + guarded install (round-42), mirroring the
  // `src`/`srcObject` traps below: a non-configurable `volume` (or a
  // throwing `defineProperty` on an exotic engine) must skip the trap —
  // `syncMedia` above still drives the native accessors — instead of
  // unwinding out of the preload and losing every wrap after this point.
  try {
    if (volume && typeof volume.get === 'function' && typeof volume.set === 'function' && volume.configurable) {
      Object.defineProperty(media, 'volume', {
        ...volume,
        get() { return mediaLevels.get(this) ?? volume.get.call(this); },
        set(value) {
          const level = Number(value);
          if (!(level >= 0 && level <= 1)) return volume.set.call(this, value);
          mediaLevels.set(this, level);
          syncMedia(this);
        },
      });
    }
  } catch {}

  // Listener wiring (`pause`/`ended`/`emptied`) is separate from active
  // tracking: an element can carry intent without ever passing through
  // `trackMedia` — already playing when the preload landed (parked
  // was-playing by a removal), or paused only by the host sweep's
  // document-query leg (`pauseMedia`). Every path that records intent
  // (track, park, host pause) ensures the listeners first, so the
  // `emptied` reset leg can actually reach `clearDeferredPlay` for a
  // parked element: without this, a reset while detached-parked left
  // the park in place and a reinsertion replayed the new resource.
  function ensureMediaEventListeners(element) {
    // One named handler per element (round-41): a listener-loop throw
    // after some events registered must be able to unregister exactly
    // those registrations, and the `trackedMedia` mark is taken only
    // after the whole loop succeeds — marking first (the old order)
    // made a mid-loop throw permanent, so no retry ever re-attempted
    // the missing listeners.
    let mediaEventHandler = null;
    try {
      if (!element || trackedMedia.has(element)) return;
      mediaEventHandler = (ev) => {
          // Per-read guards (round-39): a throwing `paused` (or `ended`)
          // getter must not skip the other read, the `activeMedia`
          // cleanup, or the `emptied` leg below — unknown reads count as
          // false for the delete, and the emptied clear still runs.
          let pausedNow = false;
          let endedNow = false;
          try { pausedNow = element.paused; } catch {}
          try { endedNow = element.ended; } catch {}
          if (pausedNow || endedNow) activeMedia.delete(element);
          // A load()/src reset discards the deferred play: resume must
          // not replay the new resource as if it were playing. This is
          // unconditional (not paused-only): a post-thaw detached-resume
          // park and an unpaused detached-playing park must also be
          // withdrawn by a reset while detached, or a reinsertion would
          // play a new resource the page never played. The clear is
          // generation-checked (`scheduleAsyncResetClear`): a stale
          // `emptied` for the pre-reset resource must not discard intent
          // a same-task `play()` recorded after the synchronous reset.
          // (A plain `pause` event must NOT do this: the host's own pause
          // fires it right after recording the intent. The page's pause
          // wrapper below clears intent instead.)
          if (ev && ev.type === 'emptied') scheduleAsyncResetClear(element);
        };
      try {
        for (const event of ['pause', 'ended', 'emptied']) {
          element.addEventListener(event, mediaEventHandler);
        }
        // Mark only after every listener registered (round-41): a
        // throw above leaves the element unmarked so the next
        // ensure retries, and the catch below unregisters whatever
        // did register so the retry cannot double-deliver.
        trackedMedia.add(element);
      } catch {
        for (const event of ['pause', 'ended', 'emptied']) {
          try { element.removeEventListener(event, mediaEventHandler); } catch {}
        }
        try { trackedMedia.delete(element); } catch {}
      }
    } catch {}
  }
  // NamedNodeMap mutation forms (`attributes.setNamedItem(...)` etc.) are
  // the remaining attribute-reset spelling: wrap them on the element's own
  // map instance at track time (best-effort — platform objects may refuse
  // own properties, in which case the prototype legs above still cover the
  // string/node forms). The map's methods take the Attr node / local name.
  const attrMapWrapped = new WeakSet();
  // `resolveClearTarget` (optional) names the media element whose deferred
  // play a reset clears — `element` itself for a media element, the CURRENT
  // parent media element for a `<source>` child (resolved at mutation time,
  // so a source moved between media elements clears its current parent).
  function wrapAttrMap(element, resolveClearTarget) {
    try {
      const map = element?.attributes;
      if (!map || attrMapWrapped.has(map) || typeof map.setNamedItem !== 'function') return;
      attrMapWrapped.add(map);
      // `clearAfterNative` (round-32, item 4): the remove forms throw
      // `NotFoundError` when the named attribute is absent, so clearing
      // before the native call discarded the deferred play for a
      // removal that changed nothing (then threw anyway). Remove legs
      // clear only AFTER the native call succeeds; set legs keep the
      // clear-before ordering (a set always replaces/adds on success,
      // and the pinned semantics clear even when the native set then
      // throws, e.g. an in-use Attr).
      const wrapMapMethod = (name, resets, clearAfterNative) => {
        try {
          const native = map[name];
          if (typeof native !== 'function') return;
          Object.defineProperty(map, name, {
            configurable: true, writable: true,
            value: function (...args) {
              const clearIfResetting = () => {
                let target = element;
                try { if (resolveClearTarget) target = resolveClearTarget(); } catch {}
                if (target) resetDeferredPlay(target);
              };
              if (!clearAfterNative && resets(...args)) clearIfResetting();
              const result = native.apply(this, args);
              if (clearAfterNative && resets(...args)) clearIfResetting();
              return result;
            },
          });
        } catch {}
      };
      const nodeResets = (attr) => ['src', 'srcobject'].includes(String(attr?.name ?? '').toLowerCase().split(':').pop());
      const nameResets = (name) => ['src', 'srcobject'].includes(String(name ?? '').toLowerCase().split(':').pop());
      wrapMapMethod('setNamedItem', (attr) => nodeResets(attr));
      wrapMapMethod('removeNamedItem', (name) => nameResets(name), true);
      wrapMapMethod('setNamedItemNS', (_ns, attr) => nodeResets(attr));
      wrapMapMethod('removeNamedItemNS', (_ns, name) => nameResets(name), true);
    } catch {}
  }
  // A `<source>` child's own NamedNodeMap (`source.attributes.setNamedItem`
  // for `src`) bypasses both the media-prototype attribute wraps and the
  // source-prototype string/node/NS wraps, exactly like a media element's
  // own map: wrap it too, clearing the PARENT media element's deferred
  // play (a source swap resets its parent's resource).
  function wrapSourceAttrMap(source, fallbackParent) {
    if (!source) return;
    // Whether a parent was discernible at wrap time: only a source that
    // had none then (a test double without a parent backref, discovered
    // through its media element's child list/query) may fall back to the
    // wrap-time parent — a source that HAD a parent and lost it was
    // removed, and its later map mutations must not clear the old parent.
    let parentWasUnset = false;
    try { parentWasUnset = !((source.parentNode ?? source.parentElement) ?? null); } catch {}
    wrapAttrMap(source, () => {
      try {
        const parent = source.parentNode ?? source.parentElement ?? null;
        if (parent) {
          if (typeof HTMLMediaElement !== 'undefined' && parent instanceof HTMLMediaElement) return parent;
          // Test doubles / non-instance parents that are tracked media still
          // count: the sets only ever hold media elements.
          if (playingMedia.has(parent) || activeMedia.has(parent)) return parent;
          // The wrap-time media element itself (identity), even when the
          // double's parent chain does not satisfy the checks above.
          if (fallbackParent && parent === fallbackParent) return parent;
          return null;
        }
        return parentWasUnset ? (fallbackParent ?? null) : null;
      } catch { return null; }
    });
  }
  // Wrap every `<source>` child of a media element (found via its `source`
  // query and/or its child list): installing only on the media element's
  // own map left source-child maps unwrapped, so a map-form source swap
  // escaped the parent's deferred-play clear.
  function wrapChildSourceAttrMaps(element) {
    if (!element) return;
    const seen = new Set();
    const wrapCandidate = (node, fromSourceQuery) => {
      if (!node || (typeof node !== 'object' && typeof node !== 'function') || seen.has(node)) return;
      seen.add(node);
      if (!fromSourceQuery) {
        let isSource = false;
        try {
          isSource = (typeof HTMLSourceElement !== 'undefined' && node instanceof HTMLSourceElement)
            || node.tagName === 'SOURCE' || node.localName === 'source' || node.nodeName === 'SOURCE';
        } catch {}
        if (!isSource) return;
      }
      wrapSourceAttrMap(node, element);
    };
    try {
      const sources = element.querySelectorAll?.('source');
      if (sources) for (const node of sources) wrapCandidate(node, true);
    } catch {}
    try {
      const kids = element.children ?? element.childNodes;
      if (kids) for (const kid of kids) wrapCandidate(kid, false);
    } catch {}
    // Document/shadow-wide `source` scan for sources linked only by their
    // parent backref (no forward child list/query on the media element):
    // wrap exactly those whose current parent is this media element.
    const wrapDocumentSources = (root) => {
      try {
        const all = root?.querySelectorAll?.('source');
        if (!all) return;
        for (const node of all) {
          try {
            if (node && (node.parentNode === element || node.parentElement === element)) {
              wrapCandidate(node, true);
            }
          } catch {}
        }
      } catch {}
    };
    try { wrapDocumentSources(document); } catch {}
    try { for (const root of [...wiredShadowRoots]) wrapDocumentSources(root); } catch {}
  }
  function trackMedia(element) {
    noteMediaConnected(element);
    ensureMediaEventListeners(element);
    wrapAttrMap(element);
    wrapChildSourceAttrMaps(element);
    activeMedia.add(element);
    syncMedia(element);
  }
  // Removal of the media element itself (not just a `<source>` child):
  // a tracked DOM element removed from the document while it carries a
  // deferred/host-paused play must leave both resume sets, or the thaw
  // replays a detached ghost (audio keeps looping from an element that
  // is no longer in the page) — but the intent is not lost: it moves to
  // `detachedResumeMedia` and a reinsertion (a page move: remove +
  // append elsewhere, possibly while still paused) restores it via
  // `restoreDetachedMediaNodes`/`pruneDetachedMedia` below. An element
  // removed while playing (no deferred intent) parks its was-playing
  // state in `detachedPlayingMedia` instead, so a same-batch move
  // re-tracks it on reinsertion; an element removed with neither
  // simply leaves tracking, as before.
  // `dropRemovedMediaNodes` walks each removed subtree (the element
  // itself, descendants, and shadow-tree content) for tracked media;
  // `pruneDetachedMedia` catches disconnections no record delivered by
  // sweep/thaw time. Never-connected media (detached `new Audio()` /
  // pool voices) is in neither path's business: it was never marked
  // `everConnectedMedia`, so every prune keeps it tracked (the pause
  // sweep and the thaw must still reach it — it sounds by design while
  // disconnected, and dropping it let it sound straight through a pause
  // or lose its resume).
  function dropRemovedMediaNodes(nodes) {
    if (!nodes) return;
    const seen = new Set();
    const stack = [];
    try { for (const node of nodes) stack.push(node); } catch { return; }
    while (stack.length) {
      const cur = stack.pop();
      if (!cur || (typeof cur !== 'object' && typeof cur !== 'function') || seen.has(cur)) continue;
      seen.add(cur);
      try {
        const isMedia = (typeof HTMLMediaElement !== 'undefined' && cur instanceof HTMLMediaElement)
          || playingMedia.has(cur) || activeMedia.has(cur);
        if (isMedia) {
          // Removal from an observed tree proves DOM membership even
          // where `isConnected` was never observed true (test doubles,
          // shadow content): mark it so later prunes treat it as DOM
          // media, then park any paused intent for a reinsertion.
          try { everConnectedMedia.add(cur); } catch {}
          const hadIntent = playingMedia.has(cur);
          const wasPlaying = !hadIntent && isActivelyPlaying(cur);
          // A park must be withdrawable by an `emptied` reset while
          // detached, even if this element never passed trackMedia.
          if (hadIntent || wasPlaying) {
            ensureMediaEventListeners(cur);
            wrapAttrMap(cur);
            wrapChildSourceAttrMaps(cur);
          }
          playingMedia.delete(cur);
          activeMedia.delete(cur);
          if (hadIntent) parkDetachedResume(cur);
          else if (wasPlaying) parkDetachedPlaying(cur);
        }
      } catch {}
      try { if (cur.shadowRoot) stack.push(cur.shadowRoot); } catch {}
      try {
        const kids = cur.children ?? cur.childNodes;
        if (kids) for (const kid of kids) stack.push(kid);
      } catch {}
    }
  }
  // A detached-resume (or was-playing) element is back in a tree:
  // re-track it and restore its intent. While still host-paused that
  // means rejoining `playingMedia` for the thaw (a was-playing element
  // still sounding is frozen by `pauseMedia`, which records that same
  // intent); if the thaw already passed while it was detached, resume
  // it now. A was-playing element still natively playing needs tracking
  // only (no play call). An ended element's intent is spent either way.
  // Final connectedness is verified here and again immediately before
  // any play(): an element appended and removed in the same task is
  // disconnected by the time its records deliver, and starting it would
  // loop audibly off-DOM while strong-held in `activeMedia` — so a
  // disconnected restore keeps only a paused-intent park (for a later
  // genuine reinsertion) and drops the was-playing park.
  function reattachDetachedMedia(element) {
    // A pending async-reset clear (emptied/observer) lands before the
    // park it targets can be restored; a play recorded after that leg
    // bumped the generation and is spared by the flush.
    flushAsyncResetClear(element);
    try {
      if (element.isConnected === false) {
        unparkDetachedPlaying(element);
        return;
      }
    } catch {}
    const hadResume = hasDetachedResume(element);
    const hadPlaying = hasDetachedPlaying(element);
    if (!hadResume && !hadPlaying) return;
    // Ended-deferred restart intent (round-46): captured after the
    // async-reset flush above (a flush that legitimately clears this
    // intent clears the flag with it). A deferred `play()` issued
    // while ended recorded `endedDeferredRestart`; detaching parked
    // the intent but must not lose the restart-on-thaw semantics —
    // the recordings below reattach it, and the ended branch keeps
    // it instead of clearing it as spent media.
    let deferredEndedRestart = false;
    try { deferredEndedRestart = !!mediaIntentStates.get(element)?.endedDeferredRestart; } catch {}
    // Ended/paused captured safely BEFORE unparking (round-47): the
    // branches below key off both, and a throwing getter there (after
    // the parks were already consumed and the element re-tracked)
    // lost the parked intent entirely — unparked, never re-recorded,
    // never played. An unreadable read here returns with both parks
    // intact, so a later reinsertion/prune sweep retries the reattach
    // instead of the intent vanishing.
    let capturedEnded;
    let capturedPaused;
    try { capturedEnded = element.ended; } catch { return; }
    try { capturedPaused = element.paused; } catch { return; }
    unparkDetachedResume(element);
    unparkDetachedPlaying(element);
    noteMediaConnected(element);
    try { everConnectedMedia.add(element); } catch {}
    trackMedia(element);
    // `trackMedia` synced the volume, but a was-playing reinsertion
    // fires no `play` event for `onPlay` to re-sync the rate from, and
    // the host rate may have changed while the element was detached:
    // sync it here so the resumed playback is not stale until the next
    // rate/play. (The parks were already unparked above; syncing the
    // rate does not disturb any remaining intent.)
    try { syncRate(element); } catch {}
    try {
      if (capturedEnded) {
        if (!deferredEndedRestart) {
          // `trackMedia` above just rejoined the strong `activeMedia`
          // set, but an ended element's intent is spent and no
          // `ended` event will refire to drop it: without this it
          // stays in `activeMedia` forever (every volume/rate sweep
          // keeps reaching it).
          activeMedia.delete(element);
          clearDeferredPlay(element);
          return;
        }
        // Deferred-ended element (round-46): the parked intent was a
        // `play()` issued while ended, so it is NOT spent — clearing
        // it here lost the restart (the thaw skipped ended media
        // without the flag). Preserve it: while host-paused, rejoin
        // the thaw replay with the flag kept; while unpaused, restart
        // now with the thaw's seek-to-0-then-play and consume the
        // flag there (a disconnected element re-parks instead, flag
        // intact in the intent state for the next reattach).
        if (paused) {
          recordDeferredPlay(element, false, true);
          return;
        }
        if (element.isConnected === false) {
          activeMedia.delete(element);
          if (hadResume) parkDetachedResume(element);
          return;
        }
        try {
          const state = mediaIntentStates.get(element);
          if (state) state.endedDeferredRestart = false;
        } catch {}
        try { element.currentTime = 0; } catch {}
        // Play-gen guarded rejection (round-55, twin of the wrapped
        // `play()` leg): a deferred play recorded while this replay
        // was in flight (stamp advanced, element re-tracked) must not
        // be dropped from `activeMedia` by this stale rejection.
        let playGenAtPlayEnded = 0;
        try { playGenAtPlayEnded = mediaIntentStates.get(element)?.playGen || 0; } catch {}
        try {
          element.play()?.catch(() => {
            try {
              if (element.paused
                && ((mediaIntentStates.get(element))?.playGen || 0) === playGenAtPlayEnded) activeMedia.delete(element);
            } catch {}
          });
        } catch {
          try {
            if (((mediaIntentStates.get(element))?.playGen || 0) === playGenAtPlayEnded) activeMedia.delete(element);
          } catch {}
        }
        return;
      }
      if (paused) {
        if (hadResume) {
          // Keep any ended-deferred restart flag (round-46): this
          // recording is the detach park's rejoin, not a new intent
          // superseding it.
          recordDeferredPlay(element, false, deferredEndedRestart);
        } else if (hadPlaying) {
          if (capturedPaused === false) pauseMedia(element);
          else recordDeferredPlay(element, false, deferredEndedRestart);
        }
      } else if (capturedPaused) {
        if (element.isConnected === false) {
          activeMedia.delete(element);
          if (hadResume) parkDetachedResume(element);
          return;
        }
        // Consume a parked ended-restart flag (round-47): this
        // element is not ended, so the deferred restart-on-thaw seek
        // is spent by this plain replay play() — leaving the flag set
        // would let a later thaw seek-to-0 a resource that was never
        // ended-deferred (mirrors the ended branch's consumption).
        try {
          const state = mediaIntentStates.get(element);
          if (state) state.endedDeferredRestart = false;
        } catch {}
        // Play-gen guarded rejection (round-55, twin of the wrapped
        // `play()` leg and the ended-reattach replay above): a
        // deferred play recorded while this replay was in flight
        // (stamp advanced, element re-tracked) must not be dropped
        // from `activeMedia` by this stale rejection.
        let playGenAtPlayReplay = 0;
        try { playGenAtPlayReplay = mediaIntentStates.get(element)?.playGen || 0; } catch {}
        try {
          element.play()?.catch(() => {
            try {
              if (element.paused
                && ((mediaIntentStates.get(element))?.playGen || 0) === playGenAtPlayReplay) activeMedia.delete(element);
            } catch {}
          });
        } catch {
          try {
            if (((mediaIntentStates.get(element))?.playGen || 0) === playGenAtPlayReplay) activeMedia.delete(element);
          } catch {}
        }
      }
    } catch {
      // Re-park on throw (round-47): anything below the pre-unpark
      // capture that still throws (a hostile `isConnected` read, a
      // recording leg) must not lose the parked intent the unparks
      // above already consumed — restore whichever parks this call
      // entered with, so the next sweep retries the reattach.
      if (hadResume) { try { parkDetachedResume(element); } catch {} }
      if (hadPlaying) { try { parkDetachedPlaying(element); } catch {} }
    }
  }
  // Reinsertion records: walk each added subtree for parked media.
  function restoreDetachedMediaNodes(nodes) {
    if (!nodes) return;
    const seen = new Set();
    const stack = [];
    try { for (const node of nodes) stack.push(node); } catch { return; }
    while (stack.length) {
      const cur = stack.pop();
      if (!cur || (typeof cur !== 'object' && typeof cur !== 'function') || seen.has(cur)) continue;
      seen.add(cur);
      try {
        if (hasDetachedResume(cur) || hasDetachedPlaying(cur)) {
          // Final connectedness, like the prune leg below: an element
          // appended + removed in the same task has a stale insertion
          // record in this batch but is disconnected by delivery time.
          // Never restore tracking or play() it here (reattach also
          // re-checks before any play); a paused-intent park survives
          // for a later genuine reinsertion, a was-playing park drops.
          if (cur.isConnected !== false) reattachDetachedMedia(cur);
          else unparkDetachedPlaying(cur);
        }
      } catch {}
      try { if (cur.shadowRoot) stack.push(cur.shadowRoot); } catch {}
      try {
        const kids = cur.children ?? cur.childNodes;
        if (kids) for (const kid of kids) stack.push(kid);
      } catch {}
    }
  }
  function pruneDetachedMedia() {
    // Parked intents whose element is connected again (a move whose
    // records were drained/missed): reattach before pruning the rest.
    for (const element of liveDetachedResumes()) {
      try {
        if (element && element.isConnected === true) reattachDetachedMedia(element);
      } catch {}
    }
    // Was-playing parks whose element is connected again (the same
    // missed-record backstop as the resume leg above): re-track a
    // moved playing element even if its insertion record was drained
    // or missed. A finally-disconnected element is left parked here;
    // only a record-proven appended+removed restore drops the park.
    for (const element of liveDetachedPlaying()) {
      try {
        if (element && element.isConnected !== false) reattachDetachedMedia(element);
      } catch {}
    }
    for (const set of [playingMedia, activeMedia]) {
      for (const element of [...set]) {
        try {
          if (!element) continue;
          if (element.isConnected === true) {
            everConnectedMedia.add(element);
            continue;
          }
          // Only elements that WERE connected (tracked-as-DOM) and are
          // now detached are pruned. Never-connected media keeps its
          // tracking no matter how often sweeps run before the pause
          // sweep or the thaw reaches it.
          if (element.isConnected === false && everConnectedMedia.has(element)) {
            const hadIntent = playingMedia.has(element);
            const wasPlaying = !hadIntent && isActivelyPlaying(element);
            // As in dropRemovedMediaNodes: the park must be
            // `emptied`-withdrawable even for never-tracked elements.
            if (hadIntent || wasPlaying) {
              ensureMediaEventListeners(element);
              wrapAttrMap(element);
              wrapChildSourceAttrMaps(element);
            }
            playingMedia.delete(element);
            activeMedia.delete(element);
            if (hadIntent) parkDetachedResume(element);
            else if (wasPlaying) parkDetachedPlaying(element);
          }
        } catch {}
      }
    }
  }
  const { play, pause } = media;
  media.pause = function () {
    clearDeferredPlay(this);
    return pause.call(this);
  };
  if (typeof media.load === 'function') {
    const loadMedia = media.load;
    media.load = function () {
      // Unconditional: also withdraws detached parks (post-thaw resume
      // park / unpaused was-playing park) for a reset while detached.
      resetDeferredPlay(this);
      return loadMedia.call(this);
    };
  }
  // A `src` assignment likewise resets the resource: clear any deferred
  // (paused) play for the old one synchronously with the assignment.
  try {
    const srcDesc = Object.getOwnPropertyDescriptor(media, 'src');
    if (srcDesc && typeof srcDesc.set === 'function' && srcDesc.configurable) {
      const nativeSrcSet = srcDesc.set;
      Object.defineProperty(media, 'src', {
        ...srcDesc,
        set(value) {
          resetDeferredPlay(this);
          return nativeSrcSet.call(this, value);
        },
      });
    }
  } catch {}
  // `srcObject` assignment is the same resource reset through the other
  // reflecting property: clear the deferred (page-intent) play with it.
  try {
    const srcObjectDesc = Object.getOwnPropertyDescriptor(media, 'srcObject');
    if (srcObjectDesc && typeof srcObjectDesc.set === 'function' && srcObjectDesc.configurable) {
      const nativeSrcObjectSet = srcObjectDesc.set;
      Object.defineProperty(media, 'srcObject', {
        ...srcObjectDesc,
        set(value) {
          resetDeferredPlay(this);
          return nativeSrcObjectSet.call(this, value);
        },
      });
    }
  } catch {}
  // Attribute-path resets (`setAttribute`/`removeAttribute` for src/
  // srcObject bypass the IDL setters above): intercept them on the media
  // prototype so a deferred play intent recorded for the old resource is
  // cleared with the reset, not replayed onto the new one at thaw. The
  // clear is unconditional (not paused-only) so a detached park is
  // withdrawn by a reset while detached, too. The NS variants
  // (`setAttributeNS`/`removeAttributeNS`) are the same reset through
  // another spelling and get the same leg: the local name after any
  // `prefix:` is what must match.
  try {
    const nsLocalName = (name) => String(name ?? '').toLowerCase().split(':').pop();
    const nsResets = (name) => {
      const attr = nsLocalName(name);
      return attr === 'src' || attr === 'srcobject';
    };
    if (typeof media.removeAttribute === 'function') {
      const nativeRemoveAttribute = media.removeAttribute;
      media.removeAttribute = function (name) {
        const attr = String(name).toLowerCase();
        if ((attr === 'src' || attr === 'srcobject')
            && attributeRemovalChanges(this, name, null, false)) resetDeferredPlay(this);
        return nativeRemoveAttribute.call(this, name);
      };
    }
    if (typeof media.setAttribute === 'function') {
      const nativeSetAttribute = media.setAttribute;
      media.setAttribute = function (name, value) {
        const attr = String(name).toLowerCase();
        if (attr === 'src' || attr === 'srcobject') resetDeferredPlay(this);
        return nativeSetAttribute.call(this, name, value);
      };
    }
    if (typeof media.removeAttributeNS === 'function') {
      const nativeRemoveAttributeNS = media.removeAttributeNS;
      media.removeAttributeNS = function (namespace, name) {
        if (nsResets(name) && attributeRemovalChanges(this, name, namespace, true)) resetDeferredPlay(this);
        return nativeRemoveAttributeNS.apply(this, arguments);
      };
    }
    if (typeof media.setAttributeNS === 'function') {
      const nativeSetAttributeNS = media.setAttributeNS;
      media.setAttributeNS = function (namespace, name, value) {
        if (nsResets(name)) resetDeferredPlay(this);
        return nativeSetAttributeNS.apply(this, arguments);
      };
    }
    if (typeof media.toggleAttribute === 'function') {
      const nativeToggleAttribute = media.toggleAttribute;
      media.toggleAttribute = function (name, force) {
        const attr = String(name).toLowerCase();
        if ((attr === 'src' || attr === 'srcobject')
            && attributeToggleChanges(this, name, force)) resetDeferredPlay(this);
        return nativeToggleAttribute.apply(this, arguments);
      };
    }
  } catch {}
  // The same deferred-intent clear for the remaining resource-reset paths:
  // `setAttributeNode`/`removeAttributeNode` (node form of the above), an
  // attached `Attr`'s `value` write (the node already in place), and a
  // `<source>` child's `src` swap (its parent media element resets).
  try {
    const attrResets = (attr) => {
      const attrName = String(attr?.name ?? '').toLowerCase().split(':').pop();
      return attrName === 'src' || attrName === 'srcobject';
    };
    if (typeof media.setAttributeNode === 'function') {
      const nativeSetAttributeNode = media.setAttributeNode;
      media.setAttributeNode = function (attr) {
        if (attrResets(attr)) resetDeferredPlay(this);
        return nativeSetAttributeNode.call(this, attr);
      };
    }
    if (typeof media.removeAttributeNode === 'function') {
      const nativeRemoveAttributeNode = media.removeAttributeNode;
      media.removeAttributeNode = function (attr) {
        // Presence probe + clear only after the native removal
        // succeeds (round-50, mirroring the `removeAttributeNodeNS`
        // twin): unlike the string forms, `removeAttributeNode`
        // THROWS when the node is not associated with this element,
        // so the old unconditional pre-native clear discarded the
        // deferred play for a removal that changed nothing (and then
        // threw anyway) — and likewise when the native call throws
        // for any other reason. Probe node presence first (the NS
        // twin's `attributeNodeRemovalChanges` by namespace/local
        // name), call native, and only then reset: a throw from the
        // native call propagates before the clear is reached.
        const resets = attrResets(attr);
        const willRemove = resets
          && attributeNodeRemovalChanges(this, attr?.namespaceURI ?? null, attr?.localName ?? attr?.name);
        const removed = nativeRemoveAttributeNode.call(this, attr);
        if (willRemove) resetDeferredPlay(this);
        return removed;
      };
    }
    // NS node forms: `setAttributeNodeNS(ns, attr)` resets on the attr's
    // local name; `removeAttributeNodeNS(ns, localName)` takes the name
    // string itself.
    if (typeof media.setAttributeNodeNS === 'function') {
      const nativeSetAttributeNodeNS = media.setAttributeNodeNS;
      media.setAttributeNodeNS = function (namespace, attr) {
        if (attrResets(attr)) resetDeferredPlay(this);
        return nativeSetAttributeNodeNS.apply(this, arguments);
      };
    }
    if (typeof media.removeAttributeNodeNS === 'function') {
      const nativeRemoveAttributeNodeNS = media.removeAttributeNodeNS;
      media.removeAttributeNodeNS = function (namespace, name) {
        // Presence probe + clear only after the native removal
        // succeeds (round-52, mirroring the round-50 `removeAttributeNode`
        // twin above): `removeAttributeNodeNS` THROWS when no such node
        // is associated, and the old pre-native clear discarded the
        // deferred play for a removal that changed nothing (then threw
        // anyway). Probe first, call native, only then reset — a throw
        // propagates before the clear is reached.
        const attr = String(name ?? '').toLowerCase().split(':').pop();
        const willRemove = (attr === 'src' || attr === 'srcobject')
          && attributeNodeRemovalChanges(this, namespace, name);
        const removed = nativeRemoveAttributeNodeNS.apply(this, arguments);
        if (willRemove) resetDeferredPlay(this);
        return removed;
      };
    }
  } catch {}
  try {
    if (typeof Attr !== 'undefined') {
      const attrValueDesc = Object.getOwnPropertyDescriptor(Attr.prototype, 'value');
      if (attrValueDesc && typeof attrValueDesc.set === 'function' && attrValueDesc.configurable) {
        const nativeAttrValueSet = attrValueDesc.set;
        Object.defineProperty(Attr.prototype, 'value', {
          ...attrValueDesc,
          set(value) {
            try {
              const owner = this.ownerElement;
              const attrName = String(this.name ?? '').toLowerCase().split(':').pop();
              // A `<source>` element's Attr resets its parent media
              // element's resource, like the source IDL/attribute wraps.
              let mediaOwner = null;
              if (owner instanceof HTMLMediaElement) {
                mediaOwner = owner;
              } else if (typeof HTMLSourceElement !== 'undefined' && owner instanceof HTMLSourceElement) {
                const parent = owner.parentNode;
                if (parent instanceof HTMLMediaElement) mediaOwner = parent;
                wrapSourceAttrMap(owner, mediaOwner);
              }
              if (mediaOwner && (attrName === 'src' || attrName === 'srcobject')) {
                resetDeferredPlay(mediaOwner);
              }
            } catch {}
            return nativeAttrValueSet.call(this, value);
          },
        });
      }
    }
  } catch {}
  try {
    if (typeof HTMLSourceElement !== 'undefined') {
      const sourceSrcDesc = Object.getOwnPropertyDescriptor(HTMLSourceElement.prototype, 'src');
      if (sourceSrcDesc && typeof sourceSrcDesc.set === 'function' && sourceSrcDesc.configurable) {
        const nativeSourceSrcSet = sourceSrcDesc.set;
        Object.defineProperty(HTMLSourceElement.prototype, 'src', {
          ...sourceSrcDesc,
          set(value) {
            try {
              const parent = this.parentNode;
              wrapSourceAttrMap(this, parent instanceof HTMLMediaElement ? parent : null);
              if (parent instanceof HTMLMediaElement) resetDeferredPlay(parent);
            } catch {}
            return nativeSourceSrcSet.call(this, value);
          },
        });
      }
    }
  } catch {}
  // Attribute-path resets on the `<source>` element itself
  // (`setAttribute`/`removeAttribute` for `src` bypass the IDL setter
  // trap above — and the media-prototype attribute wraps, since a source
  // is not a media element): route them to the parent media element's
  // deferred-play clear, synchronously with the reset.
  try {
    if (typeof HTMLSourceElement !== 'undefined') {
      const sourceProto = HTMLSourceElement.prototype;
      // Unconditional (not paused-only), like the media legs: a reset
      // while the parent is detached-parked withdraws the park.
      const clearParentMedia = (el) => {
        try {
          const parent = el.parentNode;
          wrapSourceAttrMap(el, parent instanceof HTMLMediaElement ? parent : null);
          if (parent instanceof HTMLMediaElement) resetDeferredPlay(parent);
        } catch {}
      };
      const sourceNsResets = (name) => String(name ?? '').toLowerCase().split(':').pop() === 'src';
      if (typeof sourceProto.setAttribute === 'function') {
        const nativeSourceSetAttribute = sourceProto.setAttribute;
        sourceProto.setAttribute = function (name, value) {
          if (String(name).toLowerCase() === 'src') clearParentMedia(this);
          return nativeSourceSetAttribute.call(this, name, value);
        };
      }
      if (typeof sourceProto.removeAttribute === 'function') {
        const nativeSourceRemoveAttribute = sourceProto.removeAttribute;
        sourceProto.removeAttribute = function (name) {
          if (String(name).toLowerCase() === 'src'
              && attributeRemovalChanges(this, name, null, false)) clearParentMedia(this);
          return nativeSourceRemoveAttribute.call(this, name);
        };
      }
      // Node-form attribute resets on the `<source>` element itself, like
      // the string forms above.
      if (typeof sourceProto.setAttributeNode === 'function') {
        const nativeSourceSetAttributeNode = sourceProto.setAttributeNode;
        sourceProto.setAttributeNode = function (attr) {
          if (String(attr?.name ?? '').toLowerCase().split(':').pop() === 'src') clearParentMedia(this);
          return nativeSourceSetAttributeNode.call(this, attr);
        };
      }
      if (typeof sourceProto.removeAttributeNode === 'function') {
        const nativeSourceRemoveAttributeNode = sourceProto.removeAttributeNode;
        sourceProto.removeAttributeNode = function (attr) {
          // Presence probe + parent clear only after the native
          // removal succeeds (round-50, media twin above and the
          // `removeAttributeNodeNS` twin below): a detached/foreign
          // node throws natively, and the old unconditional
          // pre-native clear discarded the parent's deferred play
          // for a removal that changed nothing.
          const resets = String(attr?.name ?? '').toLowerCase().split(':').pop() === 'src';
          const willRemove = resets
            && attributeNodeRemovalChanges(this, attr?.namespaceURI ?? null, attr?.localName ?? attr?.name);
          const removed = nativeSourceRemoveAttributeNode.call(this, attr);
          if (willRemove) clearParentMedia(this);
          return removed;
        };
      }
      // NS attribute resets on the `<source>` element itself, like the
      // string/node forms above: `setAttributeNS`/`removeAttributeNS`
      // take the (qualified/local) name as their second argument,
      // `setAttributeNodeNS(ns, attr)` the attr node, and
      // `removeAttributeNodeNS(ns, localName)` the name string.
      if (typeof sourceProto.setAttributeNS === 'function') {
        const nativeSourceSetAttributeNS = sourceProto.setAttributeNS;
        sourceProto.setAttributeNS = function (namespace, name, value) {
          if (sourceNsResets(name)) clearParentMedia(this);
          return nativeSourceSetAttributeNS.apply(this, arguments);
        };
      }
      if (typeof sourceProto.removeAttributeNS === 'function') {
        const nativeSourceRemoveAttributeNS = sourceProto.removeAttributeNS;
        sourceProto.removeAttributeNS = function (namespace, name) {
          if (sourceNsResets(name) && attributeRemovalChanges(this, name, namespace, true)) clearParentMedia(this);
          return nativeSourceRemoveAttributeNS.apply(this, arguments);
        };
      }
      if (typeof sourceProto.toggleAttribute === 'function') {
        const nativeSourceToggleAttribute = sourceProto.toggleAttribute;
        sourceProto.toggleAttribute = function (name, force) {
          if (String(name).toLowerCase() === 'src'
              && attributeToggleChanges(this, name, force)) clearParentMedia(this);
          return nativeSourceToggleAttribute.apply(this, arguments);
        };
      }
      if (typeof sourceProto.setAttributeNodeNS === 'function') {
        const nativeSourceSetAttributeNodeNS = sourceProto.setAttributeNodeNS;
        sourceProto.setAttributeNodeNS = function (namespace, attr) {
          if (sourceNsResets(attr?.name)) clearParentMedia(this);
          return nativeSourceSetAttributeNodeNS.apply(this, arguments);
        };
      }
      if (typeof sourceProto.removeAttributeNodeNS === 'function') {
        const nativeSourceRemoveAttributeNodeNS = sourceProto.removeAttributeNodeNS;
        sourceProto.removeAttributeNodeNS = function (namespace, name) {
          // Presence probe + parent clear only after the native removal
          // succeeds (round-52, media twin above): like its media twin,
          // this throws natively with no associated node, and the old
          // pre-native clear discarded the parent's deferred play for a
          // removal that changed nothing.
          const willRemove = sourceNsResets(name)
            && attributeNodeRemovalChanges(this, namespace, name);
          const removed = nativeSourceRemoveAttributeNodeNS.apply(this, arguments);
          if (willRemove) clearParentMedia(this);
          return removed;
        };
      }
    }
  } catch {}
  media.play = function () {
    if (paused) {
      // Deferred page-intent play: track the element first so its
      // resource resets (`emptied` from load/src/srcObject/attribute
      // changes, wired in `trackMedia`) clear this intent instead of
      // the thaw replaying the new resource. Captures the play-time
      // `<source>` snapshot (round-33, item 2) so a pure append that
      // preceded this play is spared by its observer leg.
      trackMedia(this);
      // Already-playing element (round-43, mirror of the Animation
      // `play()` twin below): returning without the native call would
      // leave a sounding element running straight through the host
      // pause. Pause it now (`pauseMedia` records the resume intent
      // and pauses natively); the capture-snapshot record after it
      // re-stamps the same intent for the fingerprint spare. Guarded
      // like the Animation post-start leg: a throwing `paused`/`ended`
      // read must not escape into the page's `play()` call.
      try {
        // Guarded ended read, unknown = not-ended (round-47, mirroring
        // the restart read below and the thaw): a throwing `ended`
        // getter must not skip the already-playing pause — the whole
        // condition previously threw into this catch with the sounding
        // element left running through the host pause.
        let endedNow = false;
        try { endedNow = !!this.ended; } catch {}
        // Guarded paused read, unknown = not-paused (round-48,
        // mirroring the ended read above and `pauseMedia` itself):
        // a throwing `paused` getter previously threw into this
        // catch with the sounding element left running through the
        // host pause. Unknown reads as not paused, so the
        // already-playing pause still runs.
        let pausedNow = false;
        try { pausedNow = !!this.paused; } catch {}
        if (!pausedNow && !endedNow) pauseMedia(this);
      } catch {}
      // Ended-deferred restart (round-45): a `play()` issued while
      // the element has ended is explicit restart intent — record
      // it (guarded read; unknown counts as not ended) so the thaw
      // seeks to 0 and plays instead of skipping ended media. A
      // later non-ended recording supersedes it (see
      // `recordDeferredPlay`).
      let endedAtPlay = false;
      try { endedAtPlay = !!this.ended; } catch {}
      recordDeferredPlay(this, true, endedAtPlay);
      return Promise.resolve();
    }
    trackMedia(this);
    // Play-generation stamp at call time (round-55): the sync-throw
    // and rejection cleanups below drop this element from
    // `activeMedia` only if the stamp is unchanged — a deferred
    // `play()` recorded while this call was in flight (a re-pause +
    // page play bumps `playGen` and re-tracks the element) supersedes
    // this call, and its stale failure must not drop the freshly
    // tracked element. Mirrors the thaw replay legs (round-54).
    let playGenAtPlay = 0;
    try { playGenAtPlay = mediaIntentStates.get(this)?.playGen || 0; } catch {}
    // Sync native throw (round-49): a native `play()` that throws
    // synchronously instead of returning a rejected promise must not
    // leave this element in `activeMedia` (added by `trackMedia`
    // above) as if it were playing — clean it out, then rethrow so
    // the page still sees the native failure. Mirrors the internal
    // replay sites' catch-delete. Stamp-checked (round-55, above):
    // a fresh deferred play recorded during the throwing call keeps
    // its tracking.
    let result;
    try {
      result = play.call(this);
    } catch (err) {
      try {
        if (((mediaIntentStates.get(this))?.playGen || 0) === playGenAtPlay) activeMedia.delete(this);
      } catch {}
      throw err;
    }
    // Rate sync for this element (round-53): the `play` event's
    // `onPlay` leg syncs the rate too, but a `play()` on an
    // already-playing element fires no event (and a held-out/private
    // dispatch may never reach the document listener), leaving this
    // element at a stale/page-assigned rate until the next sweep.
    // Sync directly here, mirroring the reattach leg; `syncRate` is
    // internally guarded, and the extra guard keeps a throwing
    // element from escaping the page's `play()` after it succeeded.
    try { syncRate(this); } catch {}
    // Guarded `paused` read in the rejection leg (round-49, mirroring
    // the internal replay sites): a throwing getter must not escape
    // the rejection handler as an unhandled rejection; on throw the
    // element simply stays tracked for this sweep. Play-gen guarded
    // (round-55): the rejection lands asynchronously, so a deferred
    // play recorded since this call (stamp advanced, element
    // re-tracked and now paused awaiting the thaw) must not be
    // dropped by this stale rejection.
    // Guarded attach (round-56): `result` need not be a native
    // promise — an own-property/hostile thenable whose `catch`
    // getter (or `catch` call) throws must not escape the page's
    // successful `play()` as a synchronous throw after the native
    // call already landed. The optional chain alone only covered a
    // nullish result; a missing/non-function `catch` threw too.
    try {
      result?.catch(() => {
        try {
          if (this.paused
            && ((mediaIntentStates.get(this))?.playGen || 0) === playGenAtPlay) activeMedia.delete(this);
        } catch {}
      });
    } catch {}
    return result;
  };

  if (window.AudioNode) {
    const { connect, disconnect } = AudioNode.prototype;
    AudioNode.prototype.connect = function (destination, ...ports) {
      // Guarded pre-reads (round-52): `context`/`mediaElement` getters,
      // the offline-capability probe, and the destination comparison all
      // run page code that can throw — previously any throw escaped
      // `connect` to the page before the native connect was ever
      // attempted, leaving the page's graph unbuilt. Each read is now
      // isolated: an unknown context/capability/destination falls
      // through to the native connect below, which is always attempted.
      let context;
      try { context = this.context; } catch {}
      try { trackContext(context); } catch {}
      let mediaElement;
      try { mediaElement = this.mediaElement; } catch {}
      if (mediaElement instanceof HTMLMediaElement && !routedMedia.has(mediaElement)) {
        routedMedia.add(mediaElement);
        syncMedia(mediaElement);
      }
      // Offline rendering is part of the wallpaper's own sound processing.
      // The routed mark above still applies: this element's output now goes
      // through the page's graph (offline or live), so its own volume must
      // stop being scaled by the master level here (the graph path owns it).
      // Unknown capability (throwing probe, or no context at all) bypasses
      // the master path to the native connect.
      let bypassMaster = false;
      try {
        bypassMaster = !context || typeof context.resume !== 'function' || 'startRendering' in context;
      } catch { bypassMaster = true; }
      if (bypassMaster) {
        return connect.apply(this, arguments);
      }
      let isContextDestination = false;
      try { isContextDestination = destination === context.destination; } catch {}
      if (destination && isContextDestination) {
        let master;
        try { master = masterNodes.get(context); } catch {}
        if (!master) {
          // Guarded master build (round-52): a throwing `createGain`,
          // `gain` access, or master->destination connect previously
          // escaped `connect` with the native node->destination connect
          // never attempted. On any build failure, fall through to the
          // native direct connect (always attempted; its own throw, if
          // any, is the native failure the page should see).
          try {
            master = context.createGain();
            master.gain.value = paused ? 0 : masterVolume;
            connect.call(master, destination);
          } catch {
            return connect.apply(this, arguments);
          }
          try { masterNodes.set(context, master); } catch {}
          try { masterContexts.add(masterContextRef(context)); } catch {}
          // Guarded registration (round-44): a context without a
          // callable `addEventListener` (or one that throws on
          // registration) must not escape `connect` to the page — the
          // master is already built and registered above, and the
          // node->master connection below must still run. The
          // callback body is guarded too (a throwing `state` getter at
          // event time must not escape into the dispatcher).
          try {
            context.addEventListener('statechange', () => {
              try {
                if (context.state === 'closed') {
                  masterNodes.delete(context);
                  for (const ref of [...masterContexts]) {
                    const target = derefMasterContext(ref);
                    if (!target || target === context) masterContexts.delete(ref);
                  }
                }
              } catch {}
            });
          } catch {}
        }
        // A context created or resumed while paused must not sound: suspend it now (the
        // pause-time sweep over masterNodes only sees contexts that existed back then).
        // The `state` read is guarded (round-39): a throwing getter must
        // not escape `connect` to the page after the native work above.
        // Unknown state still attempts the (already guarded) host
        // suspend — a running context mid-pause must not sound, and
        // suspending a non-running one is a no-op — so the throw is
        // treated as running for this attempt.
        if (paused) {
          let running;
          try { running = context.state === 'running'; } catch { running = true; }
          if (running) {
            // Guarded (round-52): recording the suspended context must
            // not escape `connect` after the master work above, before
            // the node->master connection below has run.
            try { addSuspendedContext(context); } catch {}
            try { callHostSuspend(context).catch(() => {}); } catch {}
          }
        }
        connect.call(this, master, ...ports);
        return destination;
      }
      return connect.apply(this, arguments);
    };
    AudioNode.prototype.disconnect = function (...args) {
      // Guarded destination resolution (round-52, twin of the connect
      // pre-reads): a throwing `context`/`destination` getter previously
      // escaped `disconnect` before the native disconnect was attempted.
      // Unknown resolution falls through to the native disconnect with
      // the caller's original arguments, which is always attempted.
      // Output-first overloads (round-54): `disconnect(output)`,
      // `disconnect(output, destination)`, and
      // `disconnect(output, destination, input)` carry the destination
      // SECOND — the old destination-first parse never matched
      // `context.destination` there, so the native disconnect ran
      // against the (never directly connected) destination while the
      // real master-routed connection kept sounding. With no second
      // argument the native disconnect-all-from-output already removes
      // the master connection, so that form passes through verbatim.
      let reroutedArgs;
      try {
        const context = this.context;
        if (context) {
          const first = args[0];
          if (typeof first === 'number') {
            if (args.length > 1 && args[1] === context.destination) {
              const master = masterNodes.get(context);
              if (master) reroutedArgs = [first, master, ...args.slice(2)];
            }
          } else if (first && first === context.destination) {
            const master = masterNodes.get(context);
            if (master) reroutedArgs = [master, ...args.slice(1)];
          }
        }
      } catch {}
      return reroutedArgs ? disconnect.call(this, ...reroutedArgs) : disconnect.apply(this, arguments);
    };
  }
  // Contexts constructed while paused start suspended (and are resumed on unpause with the
  // others), instead of only being caught if they ever connect to the destination.
  for (const name of ['AudioContext', 'webkitAudioContext']) {
    const Ctor = window[name];
    if (typeof Ctor !== 'function') continue;
    try {
      const wrapped = function (...args) {
        // `new.target` forwarded: a subclass of the wrapped constructor gets
        // instances with the subclass prototype (and its fields/methods), not
        // plain `Ctor` instances with the subclass silently dropped.
        if (!new.target) throw new TypeError("AudioContext constructor requires 'new'");
        const ctx = Reflect.construct(Ctor, args, new.target);
        trackContext(ctx);
        // Guarded `state` read (round-39, twin of the connect wrap): a
        // throwing getter must not escape the constructor to the page
        // after the native construction succeeded. Unknown state still
        // attempts the guarded host suspend (treated as running).
        if (paused) {
          let running;
          try { running = ctx.state === 'running'; } catch { running = true; }
          if (running) {
            addSuspendedContext(ctx);
            try { callHostSuspend(ctx).catch(() => {}); } catch {}
          }
        }
        return ctx;
      };
      wrapped.prototype = Ctor.prototype;
      window[name] = wrapped;
    } catch {}
  }
  // Suspend/resume symmetry: a page `ctx.resume()` while host-paused must
  // not start the context sounding mid-pause, and a page `ctx.suspend()`
  // while host-paused records the page's intent to stay suspended — the
  // host thaw resumes exactly its own suspended set minus the
  // page-suspended records (`pageSuspendedContexts`), so a context the
  // page suspended during the pause stays suspended after it. A page
  // `resume()` while paused is a deferred intent (no-op now, tracked by
  // clearing the page record and joining the host set the thaw resumes).
  // Wrapped per constructor prototype (the `webkit` prototype can be a
  // distinct object); the marker keeps a double-install inert.
  for (const name of ['AudioContext', 'webkitAudioContext']) {
    const Ctor = window[name];
    const proto = Ctor && Ctor.prototype;
    if (!proto) continue;
    if (typeof proto.suspend === 'function' && !proto.suspend.__truongpaperWrapped) {
      const nativeSuspend = proto.suspend;
      const wrappedSuspend = function (...args) {
        const result = nativeSuspend.apply(this, args);
        if (paused && !hostSuspending) addPageSuspendedContext(this);
        return result;
      };
      wrappedSuspend.__truongpaperWrapped = true;
      try { proto.suspend = wrappedSuspend; } catch {}
    }
    if (typeof proto.resume !== 'function' || proto.resume.__truongpaperWrapped) continue;
    const nativeResume = proto.resume;
    const wrappedResume = function (...args) {
      removePageSuspendedContext(this);
      if (paused) {
        // No-op for sounding now (mid-pause), but the page's resume intent
        // is deferred to the thaw: join the host-suspended set so the
        // thaw actually resumes this context.
        addSuspendedContext(this);
        return Promise.resolve();
      }
      return nativeResume.apply(this, args);
    };
    wrappedResume.__truongpaperWrapped = true;
    try { proto.resume = wrappedResume; } catch {}
  }
  function syncMasterNodes() {
    for (const context of liveMasterContexts()) {
      // Per-context guard (round-37): one context whose gain write (or
      // map lookup) throws must not abort the remaining master syncs.
      try {
        const master = masterNodes.get(context);
        if (master) master.gain.value = paused ? 0 : masterVolume;
      } catch {}
    }
  }
  defineHostControl('__truongpaper_set_volume', (token, level) => {
    if (!hostToken || token !== hostToken) return;
    masterVolume = Math.min(1, Math.max(0, Number(level) || 0));
    // Guarded sweeps (round-37, mirroring the pause sweep): a throwing
    // `querySelectorAll` or one element whose volume accessors throw
    // must not abort the remaining legs below (master nodes, subframe
    // propagation).
    for (const element of activeMedia) { try { syncMedia(element); } catch {} }
    try {
      document.querySelectorAll('video, audio').forEach((element) => {
        try { syncMedia(element); } catch {}
      });
    } catch {}
    // Shadow-tree media (round-43): `document.querySelectorAll` never
    // reaches inside a shadow root, so query every wired root too
    // (mirroring `collectAnimations`/`subframeWindows`).
    for (const root of [...wiredShadowRoots]) {
      try {
        root.querySelectorAll?.('video, audio')?.forEach?.((element) => {
          try { syncMedia(element); } catch {}
        });
      } catch {}
    }
    // A was-playing element removed while playing is parked OUT of
    // `activeMedia` but keeps sounding while detached: the volume
    // sweep must still reach it (the park itself is kept for the
    // reinsertion resume intent).
    for (const element of liveDetachedPlaying()) { try { syncMedia(element); } catch {} }
    syncMasterNodes();
    propagateVolumeToSubframes(masterVolume);
  });

  function schedule(id, frame) {
    frame.handle = requestFrame((time) => {
      frame.handle = null;
      if (paused || !frames.delete(id)) return;
      frame.callback.call(window, pageClock(time));
    });
  }

  window.requestAnimationFrame = (callback) => {
    if (typeof callback !== 'function') return requestFrame(callback);
    const id = ++nextId;
    const frame = { callback, handle: null };
    frames.set(id, frame);
    if (!paused) {
      // Roll back the registration on a throwing native request
      // (round-42): the entry was registered before `schedule` ran, and
      // keeping it would strand a frame no native handle will ever fire
      // (and no id the page can cancel — the throw reaches the page
      // before `return id`). The thaw path's per-entry catch keeps its
      // queued entries for a later retry; this immediate-registration
      // path instead propagates the native throw like an unwrapped rAF.
      try {
        schedule(id, frame);
      } catch (err) {
        try { frames.delete(id); } catch {}
        throw err;
      }
    }
    return id;
  };
  window.cancelAnimationFrame = (id) => {
    const key = Number(id);
    const frame = frames.get(key);
    if (!frame) return;
    // Guarded native cancel (round-40): a throwing `cancelFrame` must
    // not keep the entry in `frames` (the delete used to run only after
    // the cancel succeeded) or escape into the page's cancel call.
    try {
      if (frame.handle !== null) cancelFrame(frame.handle);
    } catch {} finally {
      frames.delete(key);
    }
  };

  // Idle callbacks freeze with the page clock like rAF/timers: an
  // unwrapped `requestIdleCallback` kept firing at the real rate while
  // host-paused (the browser still considers a covered page idle).
  // While paused the callback is only queued here (its native `timeout`
  // option is not even handed to the platform yet, so the paused
  // stretch does not consume the timeout budget — delivery timestamps
  // stay on the frozen page clock); the thaw reschedules every queued
  // entry natively, whose deadline is then wrapped onto the page clock
  // (`wrapNativeIdleDeadline` below). Cancelling
  // removes the queued entry (and its native handle, when scheduled).
  // Without a native pair, queued entries flush through the captured
  // native rAF with a synthetic deadline. The deadline is the frame's own
  // budget: `timeRemaining()` counts down from the frame timestamp (the
  // rAF callback argument, same timeline as the native performance clock)
  // plus a 50ms budget, so a `while (deadline.timeRemaining() > 0)` work
  // loop terminates against real elapsed time instead of spinning on a
  // constant 50. The fallback also honors `options.timeout`: a timer
  // armed at schedule time delivers with `didTimeout` set if no frame
  // arrives first (a throttled rAF must not starve the callback forever).
  // The timer is the native one (captured with the page-timer natives
  // below): the wrapped page timers freeze/scale with the page clock,
  // which would distort the timeout budget. Host pause unschedules the
  // entry (timer cleared), and the thaw re-arms it, so a paused stretch
  // does not consume the budget — matching the native path above.
  // Every delivered deadline rides the PAGE clock (round-26): its
  // `timeStamp` is page time and `timeRemaining()` counts down in page
  // milliseconds (frozen while host-paused, scaled by the host rate),
  // whether the platform supplied the deadline natively or the fallback
  // frame/timeout synthesized it. The fallback's budget is the frame's
  // page timestamp plus 50 page-ms.
  function makeIdleDeadline(frameTime, didTimeout = false) {
    let startReal = frameTime;
    if (typeof startReal !== 'number' || !Number.isFinite(startReal)) {
      try { startReal = realPerfNow(); } catch { startReal = 0; }
    }
    let startPage;
    try { startPage = pageClock(startReal); } catch { startPage = startReal; }
    if (typeof startPage !== 'number' || !Number.isFinite(startPage)) startPage = 0;
    const deadlineAt = startPage + 50;
    return {
      timeStamp: startPage,
      didTimeout: !!didTimeout,
      timeRemaining() {
        if (didTimeout) return 0;
        let now;
        try { now = pageClock(realPerfNow()); } catch { return 50; }
        if (typeof now !== 'number' || !Number.isFinite(now)) return 50;
        return Math.max(0, Math.min(50, deadlineAt - now));
      },
    };
  }
  // Wrap a platform IdleDeadline onto the page clock: `timeStamp` remaps
  // through `pageClock` (falling back to the delivery instant's page
  // time when the platform deadline carries none), `didTimeout` passes
  // through, and `timeRemaining()` counts down from the page-time
  // deadline (delivery page time plus the platform's remaining budget
  // scaled through `pageClock`) against the live page clock — so it
  // freezes while paused and scales with the host rate instead of
  // ticking in real time.
  function wrapNativeIdleDeadline(deadline) {
    let nativeStamp = null;
    try {
      const ts = deadline ? deadline.timeStamp : undefined;
      if (typeof ts === 'number' && Number.isFinite(ts)) nativeStamp = ts;
    } catch {}
    let deliveryReal = null;
    try { deliveryReal = realPerfNow(); } catch {}
    let deliveryPage;
    try { deliveryPage = pageClock(deliveryReal); } catch { deliveryPage = deliveryReal; }
    if (typeof deliveryPage !== 'number' || !Number.isFinite(deliveryPage)) deliveryPage = 0;
    let timeStamp;
    try { timeStamp = nativeStamp !== null ? pageClock(nativeStamp) : deliveryPage; } catch { timeStamp = deliveryPage; }
    if (typeof timeStamp !== 'number' || !Number.isFinite(timeStamp)) timeStamp = deliveryPage;
    let didTimeout = false;
    try { didTimeout = !!(deadline && deadline.didTimeout); } catch {}
    let remainingAtDelivery = null;
    try {
      if (deadline && typeof deadline.timeRemaining === 'function') {
        const remaining = Number(deadline.timeRemaining());
        if (Number.isFinite(remaining)) remainingAtDelivery = remaining;
      }
    } catch {}
    let deadlinePage;
    if (remainingAtDelivery !== null) {
      let scaled = remainingAtDelivery;
      try {
        const mapped = pageClock((typeof deliveryReal === 'number' ? deliveryReal : 0) + remainingAtDelivery) - deliveryPage;
        if (typeof mapped === 'number' && Number.isFinite(mapped) && mapped >= 0) scaled = mapped;
      } catch {}
      deadlinePage = deliveryPage + scaled;
    } else {
      deadlinePage = timeStamp + 50;
    }
    return {
      timeStamp,
      didTimeout,
      timeRemaining() {
        if (didTimeout) return 0;
        let now;
        try { now = pageClock(realPerfNow()); } catch { return Math.max(0, deadlinePage - deliveryPage); }
        if (typeof now !== 'number' || !Number.isFinite(now)) return Math.max(0, deadlinePage - deliveryPage);
        return Math.max(0, deadlinePage - now);
      },
    };
  }
  // Cancel an entry's fallback timeout (if armed), invalidating any
  // already-queued timeout task via the generation counter.
  function clearIdleTimeout(entry) {
    entry.timeoutGeneration = (entry.timeoutGeneration || 0) + 1;
    if (entry.timeoutHandle !== null && entry.timeoutHandle !== undefined) {
      const handle = entry.timeoutHandle;
      entry.timeoutHandle = null;
      try { if (typeof realClearTimeout === 'function') realClearTimeout(handle); } catch {}
    }
  }
  function scheduleIdleViaFrame(id, entry) {
    if (entry.scheduled || paused) return;
    entry.viaFrame = true;
    // `scheduled` is set only AFTER the frame request succeeds
    // (round-41): setting it first stranded the entry forever when
    // `requestFrame` threw — every later schedule (thaw included)
    // no-opped behind `entry.scheduled`, and the timeout arming
    // below never ran. On a throw, clear the latch and fall through
    // to arm the timeout fallback (mirroring `scheduleIdle`'s native
    // catch, which clears the latch and re-schedules via frame).
    let frameRequested = false;
    try {
      entry.handle = requestFrame((time) => {
        entry.scheduled = false;
        entry.handle = null;
        clearIdleTimeout(entry); // the frame won the race with the timeout
        if (paused) return; // stale delivery: stay queued for the thaw
        if (!idleCallbacks.delete(id)) return;
        entry.callback.call(window, makeIdleDeadline(time, false));
      });
      entry.scheduled = true;
      frameRequested = true;
    } catch {
      entry.scheduled = false;
      entry.handle = null;
    }
    let timeoutMs = null;
    try {
      const t = entry.options ? Number(entry.options.timeout) : NaN;
      if (Number.isFinite(t) && t >= 0) timeoutMs = t;
    } catch {}
    // Timeout fallback: the explicit `options.timeout` when given,
    // else — only when the frame leg failed, so a healthy frame
    // schedule keeps its exact no-timer shape — a 50ms fallback
    // (the synthetic frame budget) so the entry still delivers
    // instead of stranding queued with nothing armed.
    if (!frameRequested && timeoutMs === null) timeoutMs = 50;
    let hasRealTimer = false;
    try { hasRealTimer = typeof realSetTimeout === 'function'; } catch {}
    if (timeoutMs !== null && hasRealTimer) {
      const generation = (entry.timeoutGeneration = (entry.timeoutGeneration || 0) + 1);
      try {
        entry.timeoutHandle = realSetTimeout(() => {
          if (entry.timeoutGeneration !== generation) return; // stale/superseded
          entry.timeoutHandle = null;
          entry.scheduled = false;
          if (entry.handle !== null && entry.handle !== undefined) {
            try { cancelFrame(entry.handle); } catch {}
          }
          entry.handle = null;
          if (paused) return; // stay queued: the thaw reschedules + re-arms
          if (!idleCallbacks.delete(id)) return;
          entry.callback.call(window, makeIdleDeadline(undefined, true));
        }, timeoutMs);
        // The timeout leg is armed: latch `scheduled` for it too
        // (round-41 — load-bearing only on the frame-failed path,
        // where the frame never set it), so a thaw/cancel sees the
        // same pending shape as a frame-scheduled entry.
        entry.scheduled = true;
      } catch {
        entry.timeoutHandle = null;
        if (!frameRequested) entry.scheduled = false;
      }
    }
  }
  function scheduleIdle(id, entry) {
    if (entry.scheduled || paused) return;
    if (!nativeRequestIdle) {
      scheduleIdleViaFrame(id, entry);
      return;
    }
    entry.scheduled = true;
    entry.viaFrame = false;
    try {
      entry.handle = nativeRequestIdle((deadline) => {
        entry.scheduled = false;
        entry.handle = null;
        if (paused) return; // stale delivery: stay queued for the thaw
        if (!idleCallbacks.delete(id)) return;
        entry.callback.call(window, wrapNativeIdleDeadline(deadline));
      }, entry.options);
    } catch {
      entry.scheduled = false;
      entry.handle = null;
      scheduleIdleViaFrame(id, entry);
    }
  }
  function unscheduleIdle(entry) {
    clearIdleTimeout(entry);
    if (!entry.scheduled) return;
    entry.scheduled = false;
    const handle = entry.handle;
    entry.handle = null;
    try {
      if (entry.viaFrame) {
        if (handle !== null && handle !== undefined) cancelFrame(handle);
      } else if (nativeCancelIdle && handle !== null && handle !== undefined) {
        nativeCancelIdle(handle);
      }
    } catch {}
  }
  window.requestIdleCallback = (callback, options) => {
    if (typeof callback !== 'function') {
      // Mirror the rAF delegate: the native pair throws its own TypeError.
      if (nativeRequestIdle) return nativeRequestIdle(callback, options);
      throw new TypeError("Failed to execute 'requestIdleCallback' on 'Window': parameter 1 is not of type 'Function'.");
    }
    const id = ++nextIdleId;
    const entry = { callback, options, handle: null, scheduled: false, viaFrame: false, timeoutHandle: null, timeoutGeneration: 0 };
    idleCallbacks.set(id, entry);
    if (!paused) scheduleIdle(id, entry);
    return id;
  };
  window.cancelIdleCallback = (id) => {
    const key = Number(id);
    const entry = idleCallbacks.get(key);
    if (!entry) return;
    idleCallbacks.delete(key);
    unscheduleIdle(entry);
  };

  function pauseMedia(element) {
    noteMediaConnected(element);
    // The NamedNodeMap wrap must install on THIS path too, not only in
    // `trackMedia`: a sweep-only element (reached via the document query
    // in the host-pause sweep, never through `play`/`trackMedia`) escapes
    // the map-form src reset otherwise, and the thaw replays its new
    // resource. Same for its `<source>` children's maps (parent clear).
    // Installed before the paused/ended early-out so every sweep visit
    // ensures the maps even when no intent is recorded this time.
    wrapAttrMap(element);
    wrapChildSourceAttrMaps(element);
    // Guarded paused read, unknown = not-paused (round-48): a
    // throwing `paused` getter previously escaped `pauseMedia` here,
    // losing the pause entirely (no intent recorded, no native
    // pause) for the wrapped `play()` leg and every sweep caller.
    // Unknown reads as not paused, so the pause proceeds: intent is
    // recorded and the native pause is issued below.
    let pausedNow = false;
    try { pausedNow = !!element.paused; } catch {}
    if (pausedNow) return;
    // Guarded ended read, unknown = not-ended (round-47): a throwing
    // `ended` getter previously escaped `pauseMedia` here (the wrapped
    // `play()` leg's already-playing pause, and every sweep caller,
    // lost the pause) instead of recording intent and pausing a
    // known-unpaused element.
    try { if (element.ended) return; } catch {}
    // Intent recorded here (possibly via the sweep's document query,
    // for an element `trackMedia` never saw): its resets — `emptied`
    // included — must be able to withdraw this intent.
    ensureMediaEventListeners(element);
    recordDeferredPlay(element);
    pause.call(element);
  }

  // `document.getAnimations()` excludes animations targeting shadow-tree
  // content, so also walk every wired (open) shadow root's own animations.
  // Closed roots are unreachable here (no script can hold them except through
  // the `attachShadow` wrap below) — documented residual.
  // Drops wired roots whose host is no longer in the document (a removed
  // subtree's animations must stop being walked, and the root must become
  // collectable). The shared MutationObserver also observes the document,
  // so it is never disconnected wholesale for one root; instead the pruned
  // root is unobserved where the engine supports it (below), its host's
  // scan mark is forgotten for re-insertion, and queued records are drained
  // through the scan rather than discarded.
  function pruneDisconnectedShadowRoots() {
    // Closed audio contexts held in `suspendedContexts` must not accumulate
    // for as long as the page stays paused (strong refs): drop them on
    // every sweep — this prune runs from the observer and animation sweeps.
    liveSuspendedContexts();
    // Take queued records UP FRONT (round-31) so their `<source>`-reset
    // legs can be scheduled — keyed on the generations at this drain's
    // entry — BEFORE the prune/reattach leg below: a queued
    // reinsertion+swap drained here must not be reattached+played by
    // `pruneDetachedMedia` and only then cleared by the drain's source
    // leg (the clear drops intent, not native playback already
    // started). The records are held and drained through the scan at
    // the end of this prune, exactly as before.
    let queuedRecords = null;
    try { queuedRecords = shadowObserver?.takeRecords() ?? null; } catch {}
    try { processSourceResetRecords(queuedRecords ?? [], observerDetectionGens(queuedRecords ?? [])); } catch {}
    // The `pruneDetachedMedia` reattach backstop runs AFTER the drain
    // below (round-32, item 1): it can reattach+play a connected parked
    // element, and if it ran before the drain its reattach would flush
    // (consume) the pending `<source>`-reset clear scheduled above —
    // the drain's own drop leg could then re-park the element
    // (was-playing) and its restore leg would resurrect+play the
    // swapped resource, the later clear having already been spent.
    // Draining first (source legs scheduled, drop parks, restore
    // flushes the clear before any play) makes the drain the first
    // reattach opportunity for drained records; the backstop after it
    // still catches disconnections/reinsertions no record delivered.
    for (const root of [...wiredShadowRoots]) {
      // Per-root guard (round-40): a throwing `host.isConnected`
      // accessor (previously read outside any try) escaped this prune
      // and aborted `collectAnimations`/`pauseAnimations`; one bad
      // root now skips only itself.
      try {
      let host = null;
      try { host = wiredShadowHosts.get(root) ?? root.host ?? null; } catch {}
      if (host && host.isConnected === false) {
        wiredShadowRoots.delete(root);
        wiredShadowHosts.delete(root);
        // Remove this root's listeners (stable refs recorded at wiring)
        // before forgetting it: a re-wire must not stack duplicates, and a
        // root the page keeps alive must not keep driving this preload.
        // Per-leg guards (round-42): one throwing removal (or handler
        // read) must not skip the remaining legs, and the registry
        // delete runs in its own try so a throwing leg cannot strand
        // the pruned root in `wiredShadowHandlers` for a re-wire to
        // stack duplicates on.
        let handlers = null;
        try { handlers = wiredShadowHandlers.get(root); } catch {}
        if (handlers) {
          try { root.removeEventListener('play', handlers.onPlay, true); } catch {}
          try { root.removeEventListener('animationstart', handlers.onShadowAnimation, true); } catch {}
          try { root.removeEventListener('transitionrun', handlers.onShadowAnimation, true); } catch {}
        }
        try { wiredShadowHandlers.delete(root); } catch {}
        // Forget the host's scan mark *and its ancestors'* so a later
        // re-insertion (moved subtree) is scanned and re-wired instead of
        // skipped at the first scan-marked ancestor: the scan only descends
        // through unmarked nodes, so unmarking just the host left a pruned
        // nested host unreachable under a marked ancestor. The parent chain
        // ends at the detached root (or hops a shadow root to its host).
        try {
          let anc = host;
          while (anc) {
            scannedNodes.delete(anc);
            anc = anc.parentNode ?? anc.host ?? null;
          }
        } catch {}
        // Stop observing the pruned root where the engine supports per-target
        // unobserve (MutationObserver.unobserve, modern Chrome/WebView2;
        // feature-detected): the shared observer otherwise keeps the
        // detached root alive and delivering records. Where unavailable the
        // root stays observed (documented residual, bounded by the shadow
        // roots ever created) but is no longer wired or walked.
        try {
          if (shadowObserver && typeof shadowObserver.unobserve === 'function') shadowObserver.unobserve(root);
        } catch {}
      }
      } catch {}
    }
    // Drain queued records *through the scan* instead of discarding them:
    // takeRecords() alone dropped insertions queued before this prune (a new
    // shadow host that would then never be scanned or wired). The up-front
    // batch's `<source>` legs already ran above (before the prune/reattach
    // leg); this drain does the remaining per-record work — removal drop,
    // reinsertion restore, target/added scans.
    try {
      if (scanForShadowRootsFn) {
        // Batch-shared dedupe sets (as in the observer callback): a subtree
        // reachable through several drained records — or through a record's
        // target and its `addedNodes` — is walked once.
        const drainQueued = new Set();
        const drainSeen = new Set();
        const drainRecords = (recordsToDrain) => {
          // `<source>`-reset legs FIRST for the whole drained batch
          // (round-32, item 1), before any per-record drop/restore:
          // a same-batch reinsertion+swap must have its pending clear
          // scheduled before the restore leg can reattach+play it.
          // Deduped per record object, so the up-front scheduling for
          // the queued batch (and the explicit late-batch call below)
          // stays the single scheduling; this makes the drain itself
          // carry the ordering for every batch it is handed.
          try { processSourceResetRecords(recordsToDrain, observerDetectionGens(recordsToDrain)); } catch {}
          for (const record of recordsToDrain) {
            // Per-record guard (round-46): a throwing record (a
            // hostile `addedNodes` getter, a scan that throws on one
            // node) skips only THIS record instead of aborting the
            // whole drain (and, via the caller's catch, the late
            // batch and the drain baseline below).
            try {
              // A media element removed *itself* (or inside a removed
              // subtree) leaves the resume sets here too, not only in
              // the observer callback below.
              try { dropRemovedMediaNodes(record.removedNodes); } catch {}
              // A reinsertion drained here restores parked resume
              // intent (after this record's removal/source handling,
              // in order); a pending source-reset clear scheduled
              // above flushes in the reattach before any play.
              try { restoreDetachedMediaNodes(record.addedNodes); } catch {}
              // Target scan too (see the observer callback): a
              // declarative shadow root attaching to an already-scanned
              // host queues no `addedNodes` under it, so a drain
              // through `addedNodes` alone would lose it exactly like
              // the callback used to.
              try { scanForShadowRootsFn(record.target, drainQueued); } catch {}
              try { syncInsertedSubframes(record.target, drainSeen); } catch {}
              for (const node of record.addedNodes ?? []) {
                try { scanForShadowRootsFn(node, drainQueued); } catch {}
                // Subframe insertion sync (after the scan wires any
                // shadow roots in the subtree, so shadow-tree iframes
                // are found).
                try { syncInsertedSubframes(node, drainSeen); } catch {}
              }
            } catch { continue; }
          }
          // Drain baseline for the pure-append stale budget (round-32,
          // item 2): generations as of this drain's end, for the
          // elements its records named.
          noteObserverDrain(recordsToDrain);
        };
        if (queuedRecords?.length) drainRecords(queuedRecords);
        // Records queued while this prune ran (no page code runs during
        // most of it, but getters/scan wiring can mutate): drain them
        // the same way, `<source>` legs first for this late batch.
        const lateQueued = shadowObserver?.takeRecords();
        if (lateQueued?.length) {
          try { processSourceResetRecords(lateQueued, observerDetectionGens(lateQueued)); } catch {}
          drainRecords(lateQueued);
        }
      }
    } catch {}
    // Tracked media whose element left the document drops out of the
    // resume/volume sets on every sweep (see `dropRemovedMediaNodes`);
    // connected parked elements reattach here as the missed-record
    // backstop — after the drain above (round-32, item 1).
    try { pruneDetachedMedia(); } catch {}
  }

  // Reveal-animation check (round-37): `id` is read on exotic/fake
  // animation objects whose getter can throw — that must never abort a
  // sweep or escape into a page `animate()`/`play()`/constructor call.
  // A throwing read is treated as "not the reveal" (the animation is
  // then handled normally by the caller's own guards).
  function isRevealAnimation(animation) {
    try { return !!animation && animation.id === 'truongpaper-reveal'; } catch { return false; }
  }
  function collectAnimations() {
    pruneDisconnectedShadowRoots();
    // Unguarded `document.getAnimations()` aborted the pause sweep
    // mid-way when it threw (round-32, item 5): collect what the
    // shadow/detached legs below can still reach and continue.
    let all = new Set();
    try { all = new Set(document.getAnimations()); } catch {}
    for (const root of wiredShadowRoots) {
      try {
        if (typeof root.getAnimations === 'function') {
          for (const animation of root.getAnimations()) all.add(animation);
        }
      } catch {}
    }
    // Detached parked media subtrees: their WAAPI animations keep
    // advancing off-DOM and document.getAnimations() may miss them, so
    // collect from the parked elements themselves (pause sweep reach).
    try {
      for (const el of [...liveDetachedPlaying(), ...liveDetachedResumes()]) {
        try { for (const a of el.getAnimations?.() ?? []) all.add(a); } catch {}
        try { el.querySelectorAll?.('*').forEach?.((n) => { try { for (const a of n.getAnimations?.() ?? []) all.add(a); } catch {} }); } catch {}
      }
    } catch {}
    return [...all];
  }

  // Page-pause isolation for animations (mirrors media: the overridden
  // `media.pause` deletes from `playingMedia`): when the host pauses an
  // animation, wrap that instance's `pause` so a later PAGE-initiated pause
  // during the host pause removes it from `runningAnimations` and the thaw
  // cannot resurrect the page's own pause. Host pauses go through the
  // captured native `pause` directly, never the wrapper. Wrappers are
  // restored at thaw, so later page play()/host cycles re-wrap afresh.
  // Residual: an animation object that refuses own-property wrapping (and
  // a page pause issued through a reference obtained before wrapping while
  // the object was never host-paused) keeps the unfixed replay behaviour.
  const wrappedAnimations = new Map();
  function wrapAnimationPause(animation) {
    if (!animation || wrappedAnimations.has(animation) || typeof animation.pause !== 'function') return;
    const nativePause = animation.pause;
    let ownPause;
    try { ownPause = Object.getOwnPropertyDescriptor(animation, 'pause'); } catch {}
    const wrapper = function (...args) {
      runningAnimations.delete(animation);
      return nativePause.apply(this, args);
    };
    try {
      Object.defineProperty(animation, 'pause', { configurable: true, writable: true, value: wrapper });
    } catch {
      try { animation.pause = wrapper; } catch {}
    }
    let installed = false;
    try { installed = animation.pause === wrapper; } catch {}
    if (!installed) return;
    // `timeline`/`startTime`/`currentTime` assignment traps: writing
    // any of them while host-paused can restart the animation
    // immediately (a fresh startTime/currentTime on a paused/idle
    // animation plays it) at the wrong rate, and WAAPI seeks fire no
    // `animationstart` for the sweep to catch. Trap the setters on the
    // instance: delegate natively, then re-pause + rate-sync while
    // paused (the thaw replays via `runningAnimations`). Removed
    // again at thaw below.
    const timingTraps = {};
    for (const prop of ['timeline', 'startTime', 'currentTime']) {
      try {
        let desc = null;
        let obj = animation;
        while (obj && !desc) {
          desc = Object.getOwnPropertyDescriptor(obj, prop);
          obj = Object.getPrototypeOf(obj);
        }
        if (!desc || typeof desc.set !== 'function') continue;
        const nativeGet = desc.get;
        const nativeSet = desc.set;
        const getter = function () { return nativeGet ? nativeGet.call(this) : undefined; };
        const setter = function (value) {
          nativeSet.call(this, value);
          if (paused) {
            try { syncAnimationRate(animation); } catch {}
            // Guarded `playState` read (round-39, prototype-twin pattern
            // below): a throwing getter after the native seek landed must
            // not escape to the page, and must not skip the re-pause —
            // unknown state is treated as running so the re-pause is
            // still attempted (pausing an already-paused animation is a
            // no-op, while a seek-restarted one must not keep running).
            let playState;
            try { playState = animation.playState; } catch { playState = 'running'; }
            if (playState === 'running') {
              try { hostPauseAnimation(animation); } catch {}
            }
          }
        };
        Object.defineProperty(animation, prop, {
          configurable: true,
          enumerable: desc.enumerable,
          get: getter,
          set: setter,
        });
        const own = Object.getOwnPropertyDescriptor(animation, prop);
        if (own && own.get === getter) timingTraps[prop] = getter;
      } catch {}
    }
    wrappedAnimations.set(animation, { nativePause, ownPause, wrapper, timingTraps });
  }
  function unwrapAnimationPauses() {
    for (const [animation, record] of wrappedAnimations) {
      // Only unwrap when the CURRENT own `pause` is still the wrapper
      // this preload installed (descriptor value identical): a page
      // replacement installed during the pause must survive the thaw
      // instead of being blindly deleted/restored over.
      let ownPauseNow;
      let isOwnWrapper = false;
      try {
        ownPauseNow = Object.getOwnPropertyDescriptor(animation, 'pause');
        isOwnWrapper = !!ownPauseNow && 'value' in ownPauseNow && ownPauseNow.value === record.wrapper;
      } catch {}
      if (isOwnWrapper) {
        try {
          if (record.ownPause) Object.defineProperty(animation, 'pause', record.ownPause);
          else delete animation.pause;
        } catch {
          try { if (record.ownPause && 'value' in record.ownPause) animation.pause = record.ownPause.value; } catch {}
        }
      }
      // Drop the timing traps installed by `wrapAnimationPause` (only
      // ours — a page replacement of the accessor is left alone).
      try {
        for (const prop of Object.keys(record.timingTraps ?? {})) {
          const own = Object.getOwnPropertyDescriptor(animation, prop);
          if (own && own.get === record.timingTraps[prop]) delete animation[prop];
        }
      } catch {}
    }
    wrappedAnimations.clear();
  }
  function hostPauseAnimation(animation) {
    // Record BEFORE the native pause (round-53): a native `pause()`
    // that throws (or a wrap that throws on an exotic animation) must
    // not lose the resume intent — the animation may be partly paused
    // or still running, and the thaw's replay is what settles it (a
    // replay `play()` on an already-paused animation is harmless,
    // while an unrecorded running one sounds through the pause
    // forever). Mirrors the SMIL record-before-pause below.
    // Stamp first (round-56): every recording — including a dedupe
    // re-add of an already-recorded animation — advances the stamp,
    // so a thaw replay already in flight knows its record is stale.
    stampAnimationPause(animation);
    runningAnimations.add(animation);
    wrapAnimationPause(animation);
    const record = wrappedAnimations.get(animation);
    const nativePause = record ? record.nativePause : animation.pause;
    nativePause.call(animation);
  }

  // Inline-SVG SMIL (`<animate>`, `<animateTransform>`, `<animateMotion>`,
  // `<set>`) is not part of `document.getAnimations()` and has no
  // `animationstart` event, so the WAAPI/CSS sweeps below never see it: a
  // paused wallpaper's SMIL kept pumping. SMIL timelines are per-SVG-root:
  // `SVGSVGElement.pauseAnimations()` freezes the timeline,
  // `unpauseAnimations()` resumes it, and `getCurrentTime()`/
  // `setCurrentTime(t)` read/restore its clock. There is no SMIL playback-rate
  // setter, so a host rate is applied by stepping `setCurrentTime` forward
  // by the elapsed wall time beyond what the timeline itself advances
  // (`dt * (rate - 1)`, `syncSmilRateStepper` below) — best-effort only.
  // Only timelines the host itself paused are recorded (a page-paused SVG is
  // left alone), mirroring `runningAnimations`.
  const hostPausedSmil = new Map();
  // Pause-generation stamps (round-56, mirroring the suspended-context
  // stamps above): every host-pause recording of a timeline advances
  // its stamp. `resumeSmilAnimations` captures the stamp before
  // seeking/unpausing and drops the record only if unchanged — a
  // re-pause landing while the seek/unpause ran re-recorded the
  // timeline (new stamp), and the stale resume success must not
  // delete that fresh record.
  const hostPausedSmilGenerations = new WeakMap();
  let nextSmilPauseGeneration = 0;
  function smilPauseGenerationOf(svg) {
    try { return hostPausedSmilGenerations.get(svg); } catch { return undefined; }
  }
  function setHostPausedSmil(svg, time) {
    try { hostPausedSmilGenerations.set(svg, ++nextSmilPauseGeneration); } catch {}
    hostPausedSmil.set(svg, time);
  }
  // Internal token for host-initiated SMIL pauses (mirrors the AudioContext
  // host-suspend token): `pauseSmilAnimations` calls the (wrapped)
  // `svg.pauseAnimations()` while host-paused, and the wrap below must not
  // mistake those host pauses for a PAGE pause clearing the host record.
  let hostPausingSmil = false;
  function callHostPauseAnimations(svg) {
    const previous = hostPausingSmil;
    hostPausingSmil = true;
    try { return svg.pauseAnimations(); } finally { hostPausingSmil = previous; }
  }
  let smilRateHandle = null;
  let smilRateLast = null;
  function collectSmilSvgs() {
    const svgs = [];
    const seen = new Set();
    const usable = (svg) => svg && typeof svg.pauseAnimations === 'function';
    // Dedupe by element identity: an element parked in BOTH detached sets
    // (or reachable as a parked element and as another parked subtree's
    // descendant, or via document and a shadow root) must appear once —
    // a duplicate would make the rate stepper apply `dt * (rate - 1)`
    // twice per frame to that timeline.
    const pushSvg = (svg) => {
      if (!usable(svg) || seen.has(svg)) return;
      seen.add(svg);
      svgs.push(svg);
    };
    // Per-element guard (round-37): `usable()` reads `pauseAnimations`,
    // whose getter can throw for one element — that must skip only
    // that element, not abort the rest of the `forEach` (the outer
    // try would otherwise swallow the whole leg). Mirrors the
    // per-element detached guard below (round-36).
    const pushSvgGuarded = (svg) => {
      try { pushSvg(svg); } catch {}
    };
    try { document.querySelectorAll?.('svg')?.forEach?.(pushSvgGuarded); } catch {}
    for (const root of [...wiredShadowRoots]) {
      try { root.querySelectorAll?.('svg')?.forEach?.(pushSvgGuarded); } catch {}
    }
    for (const el of [...liveDetachedPlaying(), ...liveDetachedResumes()]) {
      // Per-element guard: one parked subtree whose query throws must
      // not skip later parked SMIL timelines (round-36 tests).
      try {
        if (usable(el) && el.localName === 'svg') pushSvg(el);
        el.querySelectorAll?.('svg')?.forEach?.(pushSvgGuarded);
      } catch {}
    }
    return svgs;
  }
  function pauseSmilAnimations() {
    for (const svg of collectSmilSvgs()) {
      if (hostPausedSmil.has(svg)) {
        // Already recorded as host-paused — but if the timeline is in
        // fact running (the page unpaused it through a path the
        // prototype wrap could not see), re-pause it here so a sweep
        // still catches the escape instead of skipping it forever.
        // Guarded per-SVG read (round-51): a throwing
        // `animationsPaused` reads UNKNOWN. For an already-recorded
        // timeline unknown means still-paused: keep the record (and its
        // recorded time) untouched instead of re-pausing/re-recording
        // off an unreadable state — the outer catch alone would have
        // reached the same `continue`, but only by also swallowing a
        // throwing re-pause below into the same bucket.
        let isPaused;
        try {
          isPaused = typeof svg.animationsPaused === 'function' ? svg.animationsPaused() : true;
        } catch { isPaused = true; }
        if (!isPaused) {
          try {
            const cur = typeof svg.getCurrentTime === 'function' ? svg.getCurrentTime() : undefined;
            if (typeof cur === 'number' && Number.isFinite(cur)) setHostPausedSmil(svg, cur);
          } catch {}
          try { callHostPauseAnimations(svg); } catch {}
        }
        continue;
      }
      // Guarded per-SVG read (round-51): a throwing `animationsPaused`
      // reads UNKNOWN = not known-paused, so the pause below is still
      // ATTEMPTED (and the timeline recorded) instead of escaping the
      // host pause entirely through the outer catch. Pausing an
      // already-paused timeline is a no-op in the native contract, so
      // the attempt is the safe side of the unknown.
      let alreadyPaused = false;
      try {
        alreadyPaused = typeof svg.animationsPaused === 'function' && svg.animationsPaused();
      } catch { alreadyPaused = false; }
      if (alreadyPaused) continue;
      try {
        let svgTime = 0;
        try { svgTime = typeof svg.getCurrentTime === 'function' ? svg.getCurrentTime() : 0; } catch {}
        // Finite check before recording (round-52, mirroring the
        // already-recorded branch above and the resume/unpause wraps):
        // a NaN/Infinity/non-number current time recorded verbatim
        // made the thaw seek to a bogus time (and keep the record).
        // Non-finite reads fall back to 0 — the same fallback as a
        // throwing/missing `getCurrentTime` — so the resume still
        // records, seeks, and unpauses instead of sticking paused.
        if (typeof svgTime !== 'number' || !Number.isFinite(svgTime)) svgTime = 0;
        // Record BEFORE the native pause (round-53, as in
        // `hostPauseAnimation`): a throwing `pauseAnimations()` must
        // not lose the resume record — the timeline may be partly
        // paused, and the thaw's seek + unpause is what settles it (the
        // host-pause token keeps this call from clearing the record
        // through the prototype wrap). Mirrors the already-recorded
        // branch above, which already records first.
        setHostPausedSmil(svg, svgTime);
        callHostPauseAnimations(svg);
      } catch {}
    }
  }
  function resumeSmilAnimations() {
    for (const [svg, svgTime] of [...hostPausedSmil]) {
      // The record is dropped only after a successful unpause (below):
      // deleting it up front lost it forever when `setCurrentTime` /
      // `unpauseAnimations` threw, leaving the timeline paused with no
      // record for a later thaw to retry.
      // Pause-generation stamp at resume time (round-56): captured
      // before any page code below (the seek/unpause reads and calls
      // can re-pause the host, re-recording this timeline with a new
      // stamp). The success delete below drops the record only if
      // the stamp is unchanged — a stale resume must not delete the
      // fresh re-pause record (the next thaw would never resume it).
      const generationAtResume = smilPauseGenerationOf(svg);
      try {
        // Respect a page seek made while paused: the timeline's current
        // time is authoritative (the recorded pre-pause time is only the
        // fallback for engines/fakes that cannot report it), so a
        // `setCurrentTime` seek during the pause survives the thaw
        // instead of being overwritten by the frozen snapshot.
        let targetTime = svgTime;
        try {
          if (typeof svg.getCurrentTime === 'function') {
            const currentTime = svg.getCurrentTime();
            if (typeof currentTime === 'number' && Number.isFinite(currentTime)) targetTime = currentTime;
          }
        } catch {}
        if (typeof svg.setCurrentTime === 'function') svg.setCurrentTime(targetTime);
        if (typeof svg.unpauseAnimations === 'function') svg.unpauseAnimations();
        // Stamp-checked delete (round-56, above): a re-record during
        // the seek/unpause (host re-pause re-stamps via
        // `setHostPausedSmil`, and may also rewrite the recorded
        // time) owns the record now — leave it for the next thaw.
        try {
          if (smilPauseGenerationOf(svg) === generationAtResume
              && hostPausedSmil.get(svg) === svgTime) hostPausedSmil.delete(svg);
        } catch {}
      } catch {}
    }
    try { syncSmilRateStepper(); } catch {}
  }
  // A page `unpauseAnimations()` while host-paused must not resume SMIL:
  // delegate natively, then immediately re-pause and keep the timeline
  // recorded for the thaw (at its current, possibly page-seeked, time).
  // The thaw's own `unpauseAnimations()` runs with `paused` already
  // cleared, so it passes through (its record is dropped right after).
  // `setCurrentTime` seeks while paused update the record in step, so
  // the thaw resumes from the seeked time (see `resumeSmilAnimations`,
  // which drops a record only after its unpause succeeds).
  // Symmetrically, a page `pauseAnimations()` while host-paused is the
  // page's own pause intent and wins over the host record: clear it, so
  // the thaw cannot unpause a timeline the page itself paused (host
  // pauses go through `callHostPauseAnimations`, never this wrap's
  // clear). The unpause wrap also re-syncs the SMIL rate stepper: the
  // stepper self-terminates when every timeline is paused, so a later
  // page unpause would otherwise run at 1x despite an active host rate.
  try {
    const SvgElementCtor = typeof SVGSVGElement !== 'undefined' ? SVGSVGElement : window.SVGSVGElement;
    if (SvgElementCtor && SvgElementCtor.prototype) {
      const nativePauseAnimations = SvgElementCtor.prototype.pauseAnimations;
      const nativeUnpauseAnimations = SvgElementCtor.prototype.unpauseAnimations;
      if (typeof nativeUnpauseAnimations === 'function'
          && !nativeUnpauseAnimations.__truongpaperWrapped) {
        const wrappedUnpauseAnimations = function (...args) {
          const result = nativeUnpauseAnimations.apply(this, args);
          if (paused) {
            try {
              let currentTime;
              try {
                currentTime = typeof this.getCurrentTime === 'function' ? this.getCurrentTime() : undefined;
              } catch {}
              if (typeof nativePauseAnimations === 'function') nativePauseAnimations.apply(this);
              else if (typeof this.pauseAnimations === 'function') callHostPauseAnimations(this);
              if (typeof currentTime === 'number' && Number.isFinite(currentTime)) {
                setHostPausedSmil(this, currentTime);
              } else if (!hostPausedSmil.has(this)) {
                setHostPausedSmil(this, 0);
              }
            } catch {}
          }
          try { syncSmilRateStepper(); } catch {}
          return result;
        };
        wrappedUnpauseAnimations.__truongpaperWrapped = true;
        SvgElementCtor.prototype.unpauseAnimations = wrappedUnpauseAnimations;
      }
      if (typeof nativePauseAnimations === 'function'
          && !nativePauseAnimations.__truongpaperWrapped) {
        const wrappedPauseAnimations = function (...args) {
          const result = nativePauseAnimations.apply(this, args);
          if (paused && !hostPausingSmil) hostPausedSmil.delete(this);
          return result;
        };
        wrappedPauseAnimations.__truongpaperWrapped = true;
        SvgElementCtor.prototype.pauseAnimations = wrappedPauseAnimations;
      }
      if (typeof SvgElementCtor.prototype.setCurrentTime === 'function'
          && !SvgElementCtor.prototype.setCurrentTime.__truongpaperWrapped) {
        const nativeSetCurrentTime = SvgElementCtor.prototype.setCurrentTime;
        const wrappedSetCurrentTime = function (...args) {
          const result = nativeSetCurrentTime.apply(this, args);
          if (paused && hostPausedSmil.has(this)
              && typeof args[0] === 'number' && Number.isFinite(args[0])) {
            setHostPausedSmil(this, args[0]);
          }
          return result;
        };
        wrappedSetCurrentTime.__truongpaperWrapped = true;
        SvgElementCtor.prototype.setCurrentTime = wrappedSetCurrentTime;
      }
    }
  } catch {}
  // Rate-stepping loop for SMIL (see above): driven by the captured native
  // rAF (not the wrapped page clock, which freezes/scales page callbacks —
  // the step must measure wall time), self-terminating while paused, at
  // rate 1, or when no SMIL SVG remains. Started only when an SVG with SMIL
  // pause support exists; re-checked from the resume path, the rate-change
  // path in `__truongpaper_apply_web_adjustments`, the mutation observer
  // (a newly inserted `<svg>` while a rate is active), and the page
  // `unpauseAnimations()` wrap (a page unpause after the stepper
  // self-terminated on all-paused timelines).
  function syncSmilRateStepper() {
    if (paused || rate === 1) { smilRateLast = null; return; }
    if (smilRateHandle !== null) return;
    if (!collectSmilSvgs().length) return;
    const step = (time) => {
      smilRateHandle = null;
      if (paused || rate === 1) { smilRateLast = null; return; }
      const svgs = collectSmilSvgs().filter((svg) => {
        // Throwing `animationsPaused` (round-54): UNKNOWN paused state
        // skips only this svg this frame (the next frame retries),
        // instead of treating it as running and stepping a timeline
        // that may in fact be paused — mirroring the finite-time skip
        // below.
        try { return !(typeof svg.animationsPaused === 'function' && svg.animationsPaused()); }
        catch { return false; }
      });
      if (!svgs.length) { smilRateLast = null; return; }
      if (smilRateLast !== null && typeof time === 'number') {
        const dt = (time - smilRateLast) / 1000;
        // Sub-second only: a long gap (hidden tab, throttled rAF) must not
        // teleport every SMIL timeline.
        if (dt > 0 && dt < 1) {
          for (const svg of svgs) {
            try {
              if (typeof svg.getCurrentTime === 'function' && typeof svg.setCurrentTime === 'function') {
                // Finite time check (round-53): a NaN/Infinity/
                // non-number `getCurrentTime()` (exotic engine/test
                // double) must not be stepped into `setCurrentTime`,
                // which would seek the timeline to a bogus time.
                // Skip only this svg this frame; the next frame
                // retries the read.
                const currentTime = svg.getCurrentTime();
                if (typeof currentTime !== 'number' || !Number.isFinite(currentTime)) continue;
                const targetTime = currentTime + dt * (rate - 1);
                if (!Number.isFinite(targetTime)) continue;
                svg.setCurrentTime(targetTime);
              }
            } catch {}
          }
        }
      }
      smilRateLast = typeof time === 'number' ? time : null;
      scheduleStep();
    };
    // Guarded schedule with a timer fallback (round-43): a throwing native
    // `requestFrame` must neither escape (initial arm, from the observer /
    // unpause callers) nor silently kill the stepper (re-arm inside
    // `step`, where the handle was already cleared). On a throw, re-arm
    // `step` through the captured native timer instead; the timer firing
    // carries no rAF timestamp, so stamp it from the native perf clock
    // (a numeric argument, when a caller supplies one, wins). Both legs
    // are guarded: if the timer arm also throws, the handle stays `null`
    // and the next external sync retries the whole schedule.
    function scheduleStep() {
      try {
        const handle = requestFrame(step);
        if (handle === null || handle === undefined) throw new Error('requestFrame returned no handle');
        smilRateHandle = handle;
        return;
      } catch {}
      smilRateHandle = null;
      try {
        const timer = typeof realSetTimeout === 'function' ? realSetTimeout : null;
        if (!timer) return;
        const handle = timer((time) => {
          let stamp = typeof time === 'number' ? time : null;
          if (stamp === null) {
            try { stamp = typeof realPerfNow === 'function' ? realPerfNow() : null; }
            catch { stamp = null; }
          }
          step(stamp);
        }, 16);
        smilRateHandle = handle === null || handle === undefined ? {} : handle;
      } catch {
        smilRateHandle = null;
      }
    }
    scheduleStep();
  }

  function pauseAnimations() {
    // SMIL timelines first (not in `getAnimations()`; see above).
    try { pauseSmilAnimations(); } catch {}
    for (const animation of collectAnimations()) {
      try {
        // The host's reveal must still finish when applying a paused
        // wallpaper. The id read lives INSIDE the per-animation try
        // (round-37, via the guarded helper): a throwing `id` getter
        // skips only this animation's reveal check, never the sweep.
        if (isRevealAnimation(animation)) continue;
        // Guarded `playState` read (round-49, twin of the seek-trap
        // read in `wrapAnimationPause`): a throwing getter must not
        // fall into the per-animation catch and skip this animation
        // entirely — unknown state reads as running, so it is still
        // host-paused below (`hostPauseAnimation` also installs the
        // seek traps via `wrapAnimationPause`) instead of running
        // through the host pause untrapped.
        let playState;
        try { playState = animation.playState; } catch { playState = 'running'; }
        if (playState === 'running') {
          hostPauseAnimation(animation);
        } else {
          // Idle/finished (and page-paused) animations are not tracked
          // for replay, but they still need their seek traps: a
          // `currentTime`/`startTime`/`timeline` assignment while
          // paused restarts one natively with no sweep to catch it.
          // Wrapping installs those traps (and the page-pause
          // interceptor); a seek-restart then host-pauses + tracks it
          // through the trap, and the thaw unwraps it again.
          wrapAnimationPause(animation);
        }
      } catch {}
    }
  }

  // Animations created through WAAPI while paused would start running (the pause-time
  // sweep and the animationstart listener only catch CSS-driven ones): pause them on
  // creation and let the resume path play them again.
  if (typeof Element !== 'undefined' && typeof Element.prototype.animate === 'function') {
    const animate = Element.prototype.animate;
    Element.prototype.animate = function (...args) {
      const animation = animate.apply(this, args);
      // Post-start processing is fully guarded (round-37): the `id`
      // read (via the guarded helper) and the `playState` read must
      // never escape into the page's `animate()` call.
      try {
        if (animation && !isRevealAnimation(animation)) {
          // Newly created WAAPI animations start at rate 1: apply the current playback
          // rate at creation (the `animationstart` listener would only catch it later,
          // and only for CSS-driven starts).
          if (rate !== 1) syncAnimationRate(animation);
          // Guarded `playState` read (round-49, as in the pause
          // sweep): unknown (throwing) reads as running, so a
          // just-started animation is still host-paused below
          // (installing the seek traps too) instead of escaping
          // through the outer catch untrapped. Read only while
          // paused, preserving the original short-circuit.
          let playState;
          if (paused) {
            try { playState = animation.playState; } catch { playState = 'running'; }
          }
          // The host's reveal exemption, as in the pause sweep: never freeze it.
          if (paused && playState === 'running') {
            try {
              hostPauseAnimation(animation);
            } catch {}
          } else if (paused) {
            // Created idle/finished while paused: no replay tracking, but
            // a later seek assignment must still be trapped.
            try { wrapAnimationPause(animation); } catch {}
          }
        }
      } catch {}
      return animation;
    };
  }

  // Direct WAAPI starts escape the sweeps above: `new Animation(...)` plays
  // and `animation.play()`/`reverse()` on an existing (possibly host-paused)
  // animation start it running while paused, at the wrong rate. Intercept
  // the prototype starts: sync the rate, then pause immediately while
  // paused (the resume path replays via `runningAnimations`). The reveal
  // exemption matches the sweeps. Host resume calls `play()` only after
  // `paused` clears, so this never fights the thaw.
  //
  // Rate sync is sign-aware: the native start just applied its own sign
  // (`reverse()` negates the rate; `play()` resumes the current direction,
  // which may be backward), so overwrite only the magnitude with the host
  // rate, preserving that sign — writing `+rate` unconditionally flipped
  // every reversed animation back to forward play.
  if (typeof Animation !== 'undefined' && Animation.prototype) {
    for (const name of ['play', 'reverse']) {
      const nativeStart = Animation.prototype[name];
      if (typeof nativeStart !== 'function') continue;
      Animation.prototype[name] = function (...args) {
        const result = nativeStart.apply(this, args);
        // Guarded post-start processing (round-37): a throwing `id`
        // (or `playState`) getter must not escape into the page's
        // `play()`/`reverse()` call after the native start succeeded.
        try {
          if (!isRevealAnimation(this)) {
            if (rate !== 1) {
              try {
                const nativeRate = this.playbackRate;
                // `reverse()` on a zero rate lands at -1 natively; keep
                // that direction instead of defaulting it forward.
                const sign = nativeRate < 0 || (nativeRate === 0 && name === 'reverse') ? -1 : 1;
                this.playbackRate = sign * rate;
              } catch {}
            }
            // Guarded `playState` read (round-49, as in the pause
            // sweep): unknown reads as running, so the just-started
            // animation is still host-paused (seek traps installed
            // by `wrapAnimationPause` inside it) instead of escaping
            // through the outer catch running through the pause.
            let playState;
            if (paused) {
              try { playState = this.playState; } catch { playState = 'running'; }
            }
            if (paused && playState === 'running') {
              try { hostPauseAnimation(this); } catch {}
            } else if (paused) {
              try { wrapAnimationPause(this); } catch {}
            }
          }
        } catch {}
        return result;
      };
    }
    // `new Animation(...)` autoplays without ever calling `play()`: wrap
    // the constructor so an animation created while paused starts paused
    // (and at the host rate), instead of running until the async
    // `animationstart` sweep catches it. `new.target` is forwarded so
    // subclasses keep their prototype, mirroring the AudioContext wrap.
    const NativeAnimation = Animation;
    const WrappedAnimation = function (...args) {
      if (!new.target) throw new TypeError("Animation constructor requires 'new'");
      const animation = Reflect.construct(NativeAnimation, args, new.target);
      // Guarded post-construction processing (round-37): a throwing
      // `id`/`playState` getter must not escape the constructor after
      // the native animation was already created.
      try {
        if (animation && !isRevealAnimation(animation)) {
          if (rate !== 1) syncAnimationRate(animation);
          // Guarded `playState` read (round-49, as in the pause
          // sweep): unknown reads as running, so the autoplaying
          // animation is still host-paused (seek traps installed)
          // instead of escaping through the outer catch running
          // through the pause.
          let playState;
          if (paused) {
            try { playState = animation.playState; } catch { playState = 'running'; }
          }
          if (paused && playState === 'running') {
            try { hostPauseAnimation(animation); } catch {}
          } else if (paused) {
            try { wrapAnimationPause(animation); } catch {}
          }
        }
      } catch {}
      return animation;
    };
    WrappedAnimation.prototype = NativeAnimation.prototype;
    try { Object.setPrototypeOf(WrappedAnimation, NativeAnimation); } catch {}
    try { window.Animation = WrappedAnimation; } catch {}
  }

  // The media element a `play` event belongs to: inside a shadow tree `event.target`
  // is retargeted to the host, so resolve through the composed path when available.
  function mediaFromEvent(event) {
    // Guarded path resolution (round-52): a page-overridden
    // `composedPath` can throw, return a non-array (no `find`), or
    // yield entries whose `instanceof` check throws — previously any
    // of those escaped the `play` listener and dropped tracking for
    // the event entirely. Fall back to `event.target` (itself a media
    // element outside shadow trees, where retargeting already
    // resolved the path); an unresolvable event simply has no media.
    try {
      const path = typeof event?.composedPath === 'function' ? event.composedPath() : null;
      if (Array.isArray(path)) {
        const found = path.find((el) => {
          try { return el instanceof HTMLMediaElement; } catch { return false; }
        });
        if (found) return found;
      }
    } catch {}
    try {
      const target = event?.target;
      return target instanceof HTMLMediaElement ? target : null;
    } catch { return null; }
  }
  function onPlay(event) {
    const element = mediaFromEvent(event);
    if (!element) return;
    trackMedia(element);
    syncRate(element);
    // Guarded (round-39): `pauseMedia` reads `element.paused` — a
    // throwing getter must not escape this listener to the page (the
    // dispatch would surface it as a listener error and the pause leg
    // would be the thing that threw). The attempt is contained here so
    // the listener itself never throws out of the play dispatch.
    if (paused) {
      try { pauseMedia(element); } catch {}
    }
  }
  document.addEventListener('play', onPlay, true);
  document.addEventListener('animationstart', () => { if (paused) pauseAnimations(); }, true);
  // Transition runs start no `animationstart`: mirror the shadow-root
  // handler's rate leg here too (round-53) so a transition started at a
  // host rate != 1 (while unpaused) is rate-synced immediately instead
  // of running at the page rate until the next sweep — the
  // `animationstart` rate leg below covers CSS animations the same way.
  document.addEventListener('transitionrun', () => {
    if (paused) pauseAnimations();
    try {
      if (rate !== 1) {
        for (const a of collectAnimations()) {
          if (!isRevealAnimation(a)) syncAnimationRate(a);
        }
      }
    } catch {}
  }, true);

  // Playback speed and picture controls (Details panel), the same math as the video host.
  let rate = 1;
  const setRate = Object.getOwnPropertyDescriptor(media, 'playbackRate');
  // Sign-aware rate sync: a reversed animation/media element (negative
  // native rate) keeps its direction — only the magnitude follows the
  // host rate. Writing `+rate` unconditionally flipped every reversed
  // element back to forward play.
  function syncRate(element) {
    try {
      let sign = 1;
      try {
        const current = setRate?.get ? setRate.get.call(element) : element.playbackRate;
        // Preserve a genuine 0 rate (round-56): `playbackRate === 0`
        // is the page's freeze intent for this element, and writing
        // `sign * rate` over it would unfreeze it at the host rate.
        // Only a readable 0 is preserved — a throwing read falls
        // through to the write below, as before.
        if (current === 0) return;
        if (current < 0) sign = -1;
      } catch {}
      if (setRate?.set) setRate.set.call(element, sign * rate);
      else element.playbackRate = sign * rate;
    } catch {}
  }
  let syncingAnimationRate = false;
  function syncAnimationRate(animation) {
    if (syncingAnimationRate) return;
    try {
      const sign = animation.playbackRate < 0 ? -1 : 1;
      syncingAnimationRate = true;
      try { animation.playbackRate = sign * rate; } finally { syncingAnimationRate = false; }
    } catch {}
  }
  // Playback-rate setter traps: a script assignment to `playbackRate`
  // while paused (or while a host rate is active) delegates natively, then
  // re-syncs the magnitude to the host rate (sign preserved) — otherwise
  // the assigned rate runs the element against the page clock until the
  // next sweep. `syncRate` writes through the captured native descriptor
  // (and `syncAnimationRate` under `syncingAnimationRate`), so neither
  // re-enters its trap.
  try {
    if (setRate?.set && setRate.configurable) {
      const nativeMediaRateSet = setRate.set;
      Object.defineProperty(media, 'playbackRate', {
        ...setRate,
        set(value) {
          nativeMediaRateSet.call(this, value);
          if (paused || rate !== 1) syncRate(this);
        },
      });
    }
  } catch {}
  try {
    if (typeof Animation !== 'undefined' && Animation.prototype) {
      let rateDesc = null;
      let rateObj = Animation.prototype;
      while (rateObj && !rateDesc) {
        rateDesc = Object.getOwnPropertyDescriptor(rateObj, 'playbackRate');
        rateObj = Object.getPrototypeOf(rateObj);
      }
      if (rateDesc && typeof rateDesc.set === 'function' && rateDesc.configurable) {
        const nativeAnimRateGet = rateDesc.get;
        const nativeAnimRateSet = rateDesc.set;
        Object.defineProperty(Animation.prototype, 'playbackRate', {
          configurable: true,
          enumerable: rateDesc.enumerable,
          get() { return nativeAnimRateGet ? nativeAnimRateGet.call(this) : undefined; },
          set(value) {
            nativeAnimRateSet.call(this, value);
            if (!syncingAnimationRate && (paused || rate !== 1) && !isRevealAnimation(this)) {
              try { syncAnimationRate(this); } catch {}
            }
          },
        });
      }
    }
  } catch {}
  // Prototype-level seek traps for `currentTime`/`startTime`/`timeline`:
  // the per-instance traps in `wrapAnimationPause` only exist on
  // animations the sweeps/creation wraps have seen, so an idle/finished
  // animation that was never swept (created before the preload, obtained
  // without the wraps) could still be seek-restarted while paused.
  // Trapping the prototype setters delegates natively, then re-pauses +
  // rate-syncs while paused (the reveal is exempt, like the rate trap);
  // on a wrapped instance this composes idempotently with its own trap
  // (the second check sees an already-paused animation). Unpaused
  // assignments pass through untouched, so the thaw still deletes only
  // the per-instance traps.
  try {
    if (typeof Animation !== 'undefined' && Animation.prototype) {
      for (const prop of ['currentTime', 'startTime', 'timeline']) {
        let desc = null;
        let obj = Animation.prototype;
        while (obj && !desc) {
          desc = Object.getOwnPropertyDescriptor(obj, prop);
          obj = Object.getPrototypeOf(obj);
        }
        if (!desc || typeof desc.set !== 'function' || !desc.configurable) continue;
        const nativeAnimTimingGet = desc.get;
        const nativeAnimTimingSet = desc.set;
        Object.defineProperty(Animation.prototype, prop, {
          configurable: true,
          enumerable: desc.enumerable,
          get() { return nativeAnimTimingGet ? nativeAnimTimingGet.call(this) : undefined; },
          set(value) {
            nativeAnimTimingSet.call(this, value);
            if (paused && !isRevealAnimation(this)) {
              try { syncAnimationRate(this); } catch {}
              // Unknown `playState` reads as running (round-43, mirroring
              // the per-instance trap in `wrapAnimationPause`): a throwing
              // getter must not skip the re-pause and leave a
              // seek-restarted animation running through the host pause.
              let playState;
              try { playState = this.playState; } catch { playState = 'running'; }
              if (playState === 'running') {
                try { hostPauseAnimation(this); } catch {}
              }
            }
          },
        });
      }
    }
  } catch {}
  // `updatePlaybackRate(rate)` changes an animation's rate without going
  // through the `playbackRate` setter trap above: re-sync the magnitude to
  // the host rate (sign preserved by `syncAnimationRate`) after it, while
  // paused or a host rate is active. The reveal animation is exempt, like
  // the setter trap.
  try {
    if (typeof Animation !== 'undefined' && Animation.prototype
        && typeof Animation.prototype.updatePlaybackRate === 'function'
        && !Animation.prototype.updatePlaybackRate.__truongpaperWrapped) {
      const nativeUpdatePlaybackRate = Animation.prototype.updatePlaybackRate;
      const wrappedUpdatePlaybackRate = function (...args) {
        const result = nativeUpdatePlaybackRate.apply(this, args);
        if (!syncingAnimationRate && (paused || rate !== 1) && !isRevealAnimation(this)) {
          try { syncAnimationRate(this); } catch {}
        }
        return result;
      };
      wrappedUpdatePlaybackRate.__truongpaperWrapped = true;
      Animation.prototype.updatePlaybackRate = wrappedUpdatePlaybackRate;
    }
  } catch {}
  // Media inside shadow trees escapes the document listeners above: `play` does not
  // reliably compose out of a shadow root, and retargeting hides the element anyway.
  // Wire the same handler into shadow roots directly — via an `attachShadow` wrap for
  // roots created after this preload ran, and a MutationObserver scan for roots that
  // already exist (open roots only; a closed root no script can reach is unreachable
  // here too, except in the one case the page itself hands the root to `attachShadow`
  // through the wrap).
  let shadowObserver = null;
  // The scan function, assigned by the observer block below so the prune
  // path (defined earlier) can drain queued records through it.
  let scanForShadowRootsFn = null;
  function wireShadowRoot(root) {
    if (!root || typeof root.addEventListener !== 'function' || wiredShadowRoots.has(root)) return;
    try {
      wiredShadowHosts.set(root, root.host ?? null);
      if (root.host) closedShadowRoots.set(root.host, root);
    } catch {}
    // Per-listener guarded installs (round-41): a throwing
    // `addEventListener` for one event must not skip the remaining
    // listeners, the handler registry, or escape into the page
    // (via the `attachShadow` wrap below) / the scan caller. The
    // wired mark is taken only after every install was ATTEMPTED
    // (below), never before — marking first made a first-listener
    // throw permanent with nothing registered at all.
    try { root.addEventListener('play', onPlay, true); } catch {}
    // Animation/transition starts inside a shadow tree do not reliably
    // compose out to the document listeners above: sweep this root's
    // animations (pause while paused, current rate otherwise) directly.
    const onShadowAnimation = () => {
      if (paused) pauseAnimations();
      if (rate !== 1) {
        for (const a of collectAnimations()) {
          if (!isRevealAnimation(a)) syncAnimationRate(a);
        }
      }
    };
    try { root.addEventListener('animationstart', onShadowAnimation, true); } catch {}
    try { root.addEventListener('transitionrun', onShadowAnimation, true); } catch {}
    // Stable refs for the prune path's removeEventListener (above).
    try { wiredShadowHandlers.set(root, { onPlay, onShadowAnimation }); } catch {}
    // Mark wired only now that every install was attempted
    // (round-41, see above): a throw at any single install no
    // longer strands the root marked-but-unwired — and roots whose
    // installs all threw are still marked, so the scan does not
    // retry a permanently refusing root on every batch.
    try { wiredShadowRoots.add(root); } catch {}
    // A document-level observer cannot see insertions inside a shadow tree:
    // observe this root too (its callback rescans recursively, below).
    try { shadowObserver?.observe(root, { childList: true, subtree: true }); } catch {}
  }
  if (typeof Element !== 'undefined' && typeof Element.prototype.attachShadow === 'function') {
    const attachShadow = Element.prototype.attachShadow;
    Element.prototype.attachShadow = function (init) {
      const root = attachShadow.call(this, init);
      // Wiring is best-effort (round-41): a throw here must never
      // escape into the page's own `attachShadow` call (losing the
      // root the page is about to use) — the root is returned
      // either way and the scan/observer legs can still wire it.
      try { wireShadowRoot(root); } catch {}
      return root;
    };
  }
  // Installs the shared shadow/subframe observer once `documentElement`
  // exists. At document-start injection it may not yet (the parser creates
  // `<html>` after the preload runs): the old `if (document.documentElement)`
  // guard then skipped this block permanently — no observer, no scan, shadow
  // media/animations/iframes escaping sync forever. `wallpaper-stage.js`
  // already retries for exactly this; mirror it: when the first attempt
  // finds no root element, a `MutationObserver` on `document` (plus a
  // DOMContentLoaded backstop) retries the install as soon as the element
  // appears, exactly once. Roots wired through the `attachShadow` wrap
  // before install are observed by the install itself.
  let shadowObserverInstalled = false;
  const installShadowObserver = () => {
    if (shadowObserverInstalled) return false;
    // Guarded ctor resolution (round-42): a hostile/replaced
    // `MutationObserver` global (throwing getter, non-constructible
    // function) must fail this attempt retryably, not unwind.
    let MutationObserverCtor = null;
    try { MutationObserverCtor = typeof MutationObserver === 'function' ? MutationObserver : null; } catch {}
    if (!MutationObserverCtor) return false;
    let rootElement = null;
    try { rootElement = document.documentElement; } catch { return false; }
    if (!rootElement) return false;
    // NOTE: `shadowObserverInstalled` is latched only after the ctor +
    // observe below succeed (round-42) — latching it here (the old
    // order) made a throwing ctor/observe permanent, so no retry through
    // the deferred-install path could ever succeed.
    // Recursive scan: `querySelectorAll` alone stays in the light DOM, so nested
    // open roots (a shadow root inside a shadow root) were never wired. Walk
    // each element's open shadow root as well; observing wired roots (above)
    // covers later insertions inside them.
    const scanForShadowRoots = (node, sharedQueued) => {
      // Queue dedupe: mark every node seen *on enqueue* (whether it was
      // already scan-marked or not) in a per-scan set, so a subtree
      // reachable through several queued ancestors is walked once per
      // scan instead of re-pushing its whole descendant list from every
      // ancestor (the old push-on-pop shape) — O(n) per scan, and the
      // pruned-host rewire pre-check below still runs on the first visit
      // to each node. Iterative stack throughout (no recursion). The
      // observer callback passes one shared set for the whole batch, so
      // a subtree reachable through several records in that callback is
      // also walked only once (batch-level dedupe across records).
      const queued = sharedQueued ?? new Set();
      const stack = [];
      const enqueue = (el) => {
        if (!el || (typeof el !== 'object' && typeof el !== 'function')) return;
        if (queued.has(el)) return;
        queued.add(el);
        stack.push(el);
      };
      enqueue(node);
      while (stack.length) {
        const cur = stack.pop();
        // Shadow check before the scanned-skip: re-inserting a pruned subtree
        // deletes only its host's scan mark, so nested hosts below it are
        // still scan-marked; checking (and re-wiring) their shadow roots
        // first makes the re-insertion rewire the whole subtree. Already
        // wired roots are left alone (and not re-walked).
        try {
          // Closed roots are null via `cur.shadowRoot`; the registry from
          // the attachShadow wrap is the only way the scan can find them.
          const root = cur.shadowRoot || closedShadowRoots.get(cur);
          if (root) {
            if (!wiredShadowRoots.has(root)) wireShadowRoot(root);
            // Descend into already-wired roots too: a pruned nested host
            // below a still-wired root only rewires when the scan reaches
            // it through this root's elements.
            enqueue(root);
          }
        } catch {}
        if (!scannedNodes.has(cur)) {
          scannedNodes.add(cur);
        }
        // Descend regardless of the scan mark: a shadow root keeps its
        // mark even when nested hosts below it were pruned, and a scanned
        // element ancestor must still recheck pruned hosts below it
        // rather than stranding a re-inserted subtree's inner roots —
        // the dedupe above is what bounds the walk, not a skip. Walk the
        // child list directly (light children + this node's shadow
        // elements via the enqueue above): `querySelectorAll('*')` per
        // node re-scanned every descendant subtree on every visit.
        try {
          const kids = cur.children ?? cur.childNodes;
          if (kids) for (const kid of kids) enqueue(kid);
        } catch {}
      }
    };
    scanForShadowRootsFn = scanForShadowRoots;
    // Guarded ctor + observe (round-42): either may throw on a hostile
    // engine/page, and a throw here must fail the attempt retryably
    // (latch stays clear, deferred install retries) instead of escaping
    // the initial install call and aborting the rest of this IIFE.
    let observer = null;
    try {
      observer = new MutationObserverCtor((records) => {
      // `<source>`-reset legs FIRST (round-31), keyed on the intent
      // generations captured at callback entry: a same-batch
      // reinsertion+swap (or a swap of a detached-parked element) must
      // have its pending clear scheduled BEFORE the prune/reattach legs
      // below can restore+play the parked intent — those legs played
      // the swapped resource natively (when unpaused) and the later
      // clear only dropped the intent, not the playback. Scheduled
      // first, the reattach's flush lands the clear (withdrawing the
      // park) before any play, and post-detection recordings are
      // spared by the detection-generation key (see
      // `scheduleAsyncResetClear`). Unconditional (not paused-only),
      // like the other resource resets, so a detached park is
      // withdrawn by a reset while detached too.
      const detectionGens = observerDetectionGens(records);
      try { processSourceResetRecords(records, detectionGens); } catch {}
      // Per-record drop -> restore, interleaved in record order like
      // the prune drain's `drainRecords` (round-33, items 1+8): the
      // media element itself removed (or inside a removed subtree)
      // drops from the resume/volume sets so the thaw cannot replay a
      // detached ghost, and media reinserted in the same record
      // restores the intent that removal parked. Interleaving (not
      // all-drops-then-all-restores) keeps a stale earlier insertion
      // record from unparking the park a LATER removal record in this
      // batch creates — the final removal must be the last word
      // (it re-parks was-playing), exactly as in the drain.
      for (const record of records) {
        try { dropRemovedMediaNodes(record.removedNodes); } catch {}
        try { restoreDetachedMediaNodes(record.addedNodes); } catch {}
      }
      // Shadow-root prune AFTER the batch's source + drop/restore legs
      // (round-33, item 1): the prune drains records queued behind
      // this batch and ends in the `pruneDetachedMedia` backstop,
      // whose reattach/prune legs must not run before this batch's
      // own drop/restore — a backstop reattach could play (or park)
      // on pre-batch state that a removal in this batch is about to
      // supersede, and the batch's restore would then unpark a park
      // the backstop just created. Source legs already ran first, so
      // a drain/backstop reattach flushed by THIS prune still lands
      // its pending `<source>`-reset clear before any play. The
      // prune's trailing backstop (`pruneDetachedMedia` inside it)
      // replaces the explicit call that used to sit here.
      pruneDisconnectedShadowRoots();
      const batchQueued = new Set();
      const batchSeen = new Set();
      for (const record of records) {
        // Scan the record TARGET (its subtree/host) — not only `addedNodes`:
        // an open declarative shadow root can attach to an already-scanned
        // host with no `addedNodes` under that host at all. In streamed HTML
        // the host was scanned before its `<template shadowrootmode>` was
        // parsed; attaching the root (at most a template-removal record
        // targeting the host) produces no insertion record for the shadow
        // content, and this document-level observer cannot see inside the
        // unwired root either — so scanning only `addedNodes` never wired
        // it, and its media/animations/iframes escaped sync permanently.
        // The target scan checks the target's own `shadowRoot` first, and
        // `batchQueued` bounds the walk to once per node per batch. Subframe
        // sync runs over the target too (same reasoning for an iframe parsed
        // into a just-attached declarative root), deduped per batch by
        // `batchSeen`.
        try { scanForShadowRoots(record.target, batchQueued); } catch {}
        try { syncInsertedSubframes(record.target, batchSeen); } catch {}
        // Per-record guard (round-44): a throwing `addedNodes` read (or
        // a scan/sync leg that escapes its own guards) skips only this
        // record instead of aborting the rest of the callback batch.
        try {
          for (const node of record.addedNodes ?? []) {
            // Scan first (wires shadow roots in the subtree), then subframe
            // sync over the flat tree so shadow-tree iframes are found too.
            scanForShadowRoots(node, batchQueued);
            syncInsertedSubframes(node, batchSeen);
          }
        } catch {}
      }
      // SMIL has no `animationstart` event: a newly inserted `<svg>` while
      // paused must be paused here, and one inserted at a host rate != 1
      // must join the `setCurrentTime` stepper.
      try {
        if (paused) { pauseSmilAnimations(); pauseAnimations(); }
        else syncSmilRateStepper();
      } catch {}
      // Drain baseline for the pure-append stale budget (round-32,
      // item 2): generations as of this callback's end (including any
      // recordings its own prune/reattach legs made), for the elements
      // its records named as targets.
        noteObserverDrain(records);
      });
      observer.observe(rootElement, { childList: true, subtree: true });
    } catch {
      try { observer?.disconnect?.(); } catch {}
      return false;
    }
    shadowObserver = observer;
    // Latch only after ctor + observe succeeded (round-42).
    shadowObserverInstalled = true;
    // Roots wired before this install (the `attachShadow` wrap runs even
    // while `documentElement` was still missing) were never observed:
    // observe them now, or insertions inside them stay invisible.
    for (const wiredRoot of [...wiredShadowRoots]) {
      try { shadowObserver.observe(wiredRoot, { childList: true, subtree: true }); } catch {}
    }
    // Roots that already existed when this preload ran (no insertion will fire).
    // Guarded (round-42): the observer is already live and latched, so a
    // throwing initial scan must not unwind the install (or the IIFE);
    // observer records will rescan their targets as they arrive.
    try { scanForShadowRoots(rootElement); } catch {}
    // Frames already present likewise get insertion sync (their load may
    // still be in flight; a completed one's state applies immediately).
    // `subframeWindows` (hoisted below) includes shadow-tree iframes from
    // the roots the scan just wired, not only the light DOM.
    try { subframeWindows().forEach(syncInsertedSubframe); } catch {}
    return true;
  };
  // Initial install guarded (round-42): even though the install now
  // fails soft internally, a throw here must fall into the deferred
  // retry below — never abort the rest of this IIFE.
  let shadowObserverReady = false;
  try { shadowObserverReady = installShadowObserver(); } catch { shadowObserverReady = false; }
  if (!shadowObserverReady) {
    // Deferred install (see above): retry until `documentElement` exists.
    // A `MutationObserver` on `document` fires when the parser inserts
    // `<html>` (the `wallpaper-stage.js` pattern); DOMContentLoaded is the
    // backstop if the mutation path is unavailable in some engine.
    let retryObserver = null;
    const retryInstall = () => {
      let ready = false;
      try { ready = installShadowObserver(); } catch { ready = false; }
      if (!ready) return;
      try { retryObserver?.disconnect(); } catch {}
      retryObserver = null;
    };
    try {
      if (typeof MutationObserver === 'function') {
        retryObserver = new MutationObserver(retryInstall);
        retryObserver.observe(document, { childList: true });
      }
    } catch {}
    try { document.addEventListener?.('DOMContentLoaded', retryInstall, { once: true }); } catch {}
  }
  document.addEventListener('animationstart', () => {
    if (rate !== 1) for (const a of collectAnimations()) { if (!isRevealAnimation(a)) syncAnimationRate(a); }
  }, true);
  // Wallpapers animate from the frame timestamp, performance.now(), Date.now() (GSAP, most
  // canvas effects) or timers: all of them run at `rate` and freeze while paused. `new
  // Date()` with no arguments joins the same page clock (below); explicit-argument
  // construction keeps native semantics. Residual escapes, best-effort only: Web Workers
  // run their own clocks (terminating one to freeze it would kill its state, so workers
  // are left running and documented here rather than silently assumed frozen), and event
  // timestamps are remapped only where `Event.prototype.timeStamp` is wrappable.
  const realPerfNow = performance.now.bind(performance);
  const realDateNow = Date.now;
  let clockBase = 0;
  let realBase = 0;
  let dateBase = realDateNow();
  let dateRealBase = dateBase;
  // Paused stretches do not advance the page clocks: the effective real time subtracts the
  // accumulated paused duration (and the current stretch), identically for the performance
  // and the Date timelines (elapsed durations are timeline-independent).
  let pausedAccum = 0;
  let pausedSincePerf = null;
  let pausedSinceDate = null;
  const effectivePerf = (real) => real - pausedAccum - (pausedSincePerf === null ? 0 : real - pausedSincePerf);
  const effectiveDate = (real) => real - pausedAccum - (pausedSinceDate === null ? 0 : real - pausedSinceDate);
  const pageClock = (real) => clockBase + (effectivePerf(real) - realBase) * rate;
  const pageDateNow = () => Math.floor(dateBase + (effectiveDate(realDateNow()) - dateRealBase) * rate);
  try {
    Object.defineProperty(performance, 'now', { configurable: true, writable: true, value: () => pageClock(realPerfNow()) });
  } catch {}
  // `new Date()` (no arguments) returns the frozen/scaled page time instead of escaping
  // the clock freeze; explicit arguments delegate to the native constructor. Guards keep
  // this inert where `window.Date` is not a constructor (test doubles).
  const RealDate = window.Date;
  if (typeof RealDate === 'function') {
    const FrozenDate = function (...args) {
      // Called without `new`, native `Date()` returns a *string* — mirror that.
      if (!new.target) return new RealDate(pageDateNow()).toString();
      // `new.target` is forwarded so `class X extends Date` keeps working: the
      // instance gets the subclass's prototype (not just `RealDate.prototype`), and
      // `instanceof X` / subclass methods/fields behave as with the native wrapper.
      const values = args.length === 0 ? [pageDateNow()] : args;
      return Reflect.construct(RealDate, values, new.target);
    };
    FrozenDate.prototype = RealDate.prototype;
    Object.setPrototypeOf(FrozenDate, RealDate);
    FrozenDate.now = pageDateNow;
    try { window.Date = FrozenDate; } catch {}
  } else {
    try { Date.now = pageDateNow; } catch {}
  }
  // Event timestamps ride the real performance timeline: remap reads through the page
  // clock where the platform allows wrapping the getter. Spec `timeStamp` is immutable
  // per event, but a live remap would mutate already-dispatched events as pause/rate
  // changes move the page clock — so the remapped value is cached per event object
  // (WeakMap) at first read: stored events keep the timestamp they were read with.
  // Known residual: an event first read only *after* a pause/rate change maps its real
  // timestamp through the page clock at read time, not at dispatch — event
  // construction cannot be intercepted universally, so dispatch-time stamping for
  // every event type (capture listeners per type) is deliberately not attempted.
  try {
    if (typeof Event !== 'undefined') {
      const ts = Object.getOwnPropertyDescriptor(Event.prototype, 'timeStamp');
      if (ts && typeof ts.get === 'function' && ts.configurable) {
        const realTimeStamp = ts.get;
        const remappedTimeStamps = new WeakMap();
        Object.defineProperty(Event.prototype, 'timeStamp', {
          configurable: true,
          get() {
            if (!remappedTimeStamps.has(this)) {
              remappedTimeStamps.set(this, pageClock(realTimeStamp.call(this)));
            }
            return remappedTimeStamps.get(this);
          },
        });
      }
    }
  } catch {}
  // `document.timeline.currentTime` rides the same timeline as
  // performance.now(): remap reads through the page clock so direct
  // readers see frozen/scaled time while paused or rate-modified
  // (native animations themselves are paused/rate-synced separately).
  try {
    const tl = document.timeline;
    // `currentTime` is declared on `AnimationTimeline.prototype` in spec
    // engines, not on `DocumentTimeline.prototype` (the instance's immediate
    // prototype) — an immediate-prototype lookup misses it and the remap
    // never installs. Walk the prototype chain to find the descriptor and
    // install the remap on the prototype that actually declares it.
    let tlDesc = null;
    let tlFoundProto = null;
    let tlObj = tl ?? null;
    while (tlObj && !tlDesc) {
      tlDesc = Object.getOwnPropertyDescriptor(tlObj, 'currentTime');
      if (tlDesc) tlFoundProto = tlObj;
      if (!tlDesc) tlObj = Object.getPrototypeOf(tlObj);
    }
    if (tlDesc && tlFoundProto && typeof tlDesc.get === 'function' && tlDesc.configurable) {
      const realTlCurrentTime = tlDesc.get;
      Object.defineProperty(tlFoundProto, 'currentTime', {
        configurable: true, enumerable: tlDesc.enumerable,
        get() {
          const v = realTlCurrentTime.call(this);
          return v === null || v === undefined ? v : pageClock(v);
        },
      });
    }
  } catch {}
  // Timers run on the page clock and freeze with it: each entry tracks its due time in page
  // milliseconds, the underlying real timer is cancelled while paused, and remaining time
  // (due - pageNow, scaled by rate) is re-armed on resume. Ids are ours, so clear* is wrapped
  // to match.
  const realSetTimeout = window.setTimeout;
  const realClearTimeout = window.clearTimeout;
  const pendingTimers = new Map();
  let nextTimerId = 0;
  function scheduleTimer(entry) {
    if (entry.handle !== null || paused) return;
    // Arm generation (round-55, mirroring the idle-timeout generation
    // leg): advanced on every arm and captured by the native callback
    // below, so `fireTimer` can tell a stale callback (queued when
    // its arm was cancelled/frozen, firing after a thaw re-armed the
    // entry) from the live arm — the stale one must not null the LIVE
    // handle or run the handler a second time. The arm holder also
    // captures this arm's own handle for the identity check there.
    const generation = (entry.timerGeneration = (entry.timerGeneration || 0) + 1);
    const arm = { handle: null };
    // Guarded native arm (round-39): a throwing `realSetTimeout` skips
    // only this op — the entry stays pending with a null handle (a
    // later thaw/rearm retries it) instead of aborting the caller's
    // sweep (thaw, rate change, interval rearm) mid-loop.
    try {
      const remainingReal = Math.max(0, (entry.duePage - pageClock(realPerfNow())) / rate);
      arm.handle = realSetTimeout(() => fireTimer(entry, generation, arm.handle), remainingReal);
      entry.handle = arm.handle;
    } catch {
      entry.handle = null;
    }
  }
  function fireTimer(entry, generation, handle) {
    // Generation/handle check (round-55): a native callback already
    // queued when this arm was frozen/cancelled (or superseded by a
    // thaw re-arm) carries an old generation/handle. Firing it must
    // not null the CURRENT arm's handle (losing the live timer), run
    // the handler early/duplicately, or re-arm a duplicate interval
    // in the finally leg below — bail out untouched, leaving the
    // live arm (or the thaw re-arm) to fire. A callback with no
    // captured generation (legacy direct calls) checks handle only.
    if (generation !== undefined && entry.timerGeneration !== generation) return;
    if (handle !== undefined && entry.handle !== handle) return;
    entry.handle = null;
    if (!pendingTimers.has(entry.id)) return;
    // A native callback already queued when pause froze timers must not run its
    // handler while paused (rAF has the same guard): leave the entry pending —
    // thawTimers() re-arms it on resume with its page-clock due time intact.
    if (paused) return;
    if (entry.intervalMs === null) {
      pendingTimers.delete(entry.id);
    } else {
      entry.duePage = Math.max(entry.duePage + entry.intervalMs, pageClock(realPerfNow()) + entry.intervalMs);
    }
    // Native timers call handlers with `window`/`globalThis` as `this` (never the timer
    // entry), and a throwing interval handler must not kill the interval's re-arm.
    try {
      if (typeof entry.handler === 'function') entry.handler.call(window, ...entry.args);
      else if (typeof entry.handler === 'string') (0, eval)(entry.handler);
    } finally {
      if (entry.intervalMs !== null && pendingTimers.has(entry.id)) {
        // The handler may have rearmed this entry while it ran (rate change
        // or thaw): that handle is stale now that fireTimer rearms it
        // itself, and `scheduleTimer`'s guard would suppress this rearm
        // behind it, leaving the interval on the mid-handler schedule.
        // Cancel the stale handle before nulling + rearming.
        // Guarded (round-39): a throwing cancel must not skip the
        // rearm below (or escape the native timer callback).
        if (entry.handle !== null) {
          try { realClearTimeout(entry.handle); } catch {}
          entry.handle = null;
        }
        scheduleTimer(entry);
      }
    }
  }
  // Shared handler validation (round-31 wrapper check, round-32 entry
  // guard): native timers throw a TypeError for a handler that is
  // neither callable nor a string. The wrappers below validate with
  // their own api name as before; validating again at entry creation
  // keeps a dead, forever-rescheduling entry out of `pendingTimers`
  // on every path that creates one.
  function validateTimerHandler(handler, api) {
    if (typeof handler !== 'function' && typeof handler !== 'string') {
      throw new TypeError(`Failed to execute '${api}' on 'Window': parameter 1 is not of type 'Function'.`);
    }
  }
  function addTimer(handler, delay, intervalMs, args) {
    validateTimerHandler(handler, intervalMs === null ? 'setTimeout' : 'setInterval');
    const id = ++nextTimerId;
    const ms = Math.max(0, Number(delay) || 0);
    const entry = { id, handler, args, intervalMs, duePage: pageClock(realPerfNow()) + ms, handle: null, timerGeneration: 0 };
    pendingTimers.set(id, entry);
    scheduleTimer(entry);
    return id;
  }
  function freezeTimers() {
    for (const entry of pendingTimers.values()) {
      if (entry.handle !== null) {
        // Guarded native cancel (round-39): a throwing
        // `realClearTimeout` skips only this cancel (the handle is
        // still nulled so the entry rearms cleanly if it ever fires)
        // instead of aborting the freeze for every later timer.
        try { realClearTimeout(entry.handle); } catch {}
        entry.handle = null;
      }
    }
  }
  function thawTimers() {
    for (const entry of pendingTimers.values()) scheduleTimer(entry);
  }
  if (typeof realSetTimeout === 'function') {
    // Native timer wrappers throw a TypeError for a handler that is
    // neither callable nor a string (`setTimeout(null)`, an object, a
    // number…); accepting them here left a dead entry in `pendingTimers`
    // — for intervals, one rescheduling forever as a no-op in
    // `fireTimer`. Validate at the wrapper (mirroring the native
    // error shape) so no such entry is ever created; function and
    // string handlers keep their exact existing semantics.
    window.setTimeout = (handler, delay, ...args) => {
      validateTimerHandler(handler, 'setTimeout');
      return addTimer(handler, delay, null, args);
    };
    window.setInterval = (handler, delay, ...args) => {
      validateTimerHandler(handler, 'setInterval');
      const ms = Math.max(1, Number(delay) || 0);
      return addTimer(handler, ms, ms, args);
    };
    const clearTimer = (id) => {
      const entry = pendingTimers.get(Number(id));
      if (!entry) return;
      // Guarded native clear (round-40): a throwing `realClearTimeout`
      // must not keep the entry pending (the delete used to run only
      // after it succeeded) or escape into the page's clear call.
      try {
        if (entry.handle !== null) realClearTimeout(entry.handle);
      } catch {} finally {
        pendingTimers.delete(entry.id);
      }
    };
    window.clearTimeout = clearTimer;
    window.clearInterval = clearTimer;
  }
  defineHostControl('__truongpaper_apply_web_adjustments', (token, adj) => {
    if (!hostToken || token !== hostToken) return;
    // Guarded clocks BEFORE committing `lastAdjustments` (round-41,
    // mirroring `__truongpaper_set_paused`): the old order committed
    // the adjustment, then read `realPerfNow()`/`realDateNow()`
    // unguarded — a throw there escaped with `lastAdjustments`
    // already set, skipping every rate/style/subframe sync below,
    // and the host's retry re-applied the same poisoned adjustment.
    // Compute both clock legs up front instead; a throwing or
    // non-finite read falls back to that leg's LAST base values
    // (bases unchanged), and every sync below still runs.
    const next = Math.min(3, Math.max(0.1, Number(adj?.playbackSpeed ?? 1) || 1));
    let pendingClockBase = clockBase;
    let pendingRealBase = realBase;
    let pendingDateBase = dateBase;
    let pendingDateRealBase = dateRealBase;
    if (next !== rate) {
      try {
        const now = realPerfNow();
        if (typeof now === 'number' && Number.isFinite(now)) {
          const computedClockBase = pageClock(now);
          const computedRealBase = effectivePerf(now);
          pendingClockBase = computedClockBase;
          pendingRealBase = computedRealBase;
        }
      } catch {}
      try {
        const dateNow = realDateNow();
        if (typeof dateNow === 'number' && Number.isFinite(dateNow)) {
          const computedDateBase = dateBase + (effectiveDate(dateNow) - dateRealBase) * rate;
          const computedDateRealBase = effectiveDate(dateNow);
          pendingDateBase = computedDateBase;
          pendingDateRealBase = computedDateRealBase;
        }
      } catch {}
    }
    lastAdjustments = adj;
    if (next !== rate) {
      clockBase = pendingClockBase;
      realBase = pendingRealBase;
      dateBase = pendingDateBase;
      dateRealBase = pendingDateRealBase;
      rate = next;
      // Guarded sweeps (round-37, mirroring the pause sweep): a throwing
      // `querySelectorAll` or element must not abort the animation
      // rate sync, SMIL stepper, timer re-arm or the style legs below.
      try {
        document.querySelectorAll('video, audio').forEach((element) => {
          try { syncRate(element); } catch {}
        });
      } catch {}
      // Shadow-tree media (round-43): query every wired shadow root too —
      // the document query above never reaches inside one.
      for (const root of [...wiredShadowRoots]) {
        try {
          root.querySelectorAll?.('video, audio')?.forEach?.((element) => {
            try { syncRate(element); } catch {}
          });
        } catch {}
      }
      for (const element of activeMedia) { try { syncRate(element); } catch {} }
      // Detached was-playing parks (see the volume sweep): rate must
      // reach an element still sounding while detached, park kept.
      for (const element of liveDetachedPlaying()) { try { syncRate(element); } catch {} }
      for (const a of collectAnimations()) {
        if (!isRevealAnimation(a)) syncAnimationRate(a);
      }
      // SMIL has no rate setter: (re)start the `setCurrentTime` stepper at
      // the new rate (it self-terminates at rate 1 / while paused).
      try { syncSmilRateStepper(); } catch {}
      // Pending native timers were armed with the old rate's remaining time: cancel and
      // re-arm each one so the new rate applies immediately instead of after the old
      // (already-scheduled) delay elapses.
      for (const entry of pendingTimers.values()) {
        if (entry.handle !== null) {
          // Guarded native cancel (round-39, twin of `freezeTimers`):
          // a throwing `realClearTimeout` skips only this cancel (the
          // handle is still nulled and the entry re-armed below via the
          // guarded `scheduleTimer`) instead of aborting the remaining
          // re-arms and the style legs after this loop.
          try { realClearTimeout(entry.handle); } catch {}
          entry.handle = null;
        }
        scheduleTimer(entry);
      }
    }
    // Guarded style legs (round-40): a null `documentElement` (the old
    // early return) or a throwing `root.style` getter/setter for one
    // property must not skip the remaining properties or the subframe
    // propagation below — the top frame's rate/style state already
    // changed above, so subframes must still receive the adjustment.
    let root = null;
    try { root = document.documentElement; } catch { root = null; }
    try {
      if (root) {
        const zoom = Number(adj?.zoom ?? 1);
        const x = Number(adj?.offsetX ?? 0) * 50;
        const y = Number(adj?.offsetY ?? 0) * 50;
        const brightness = 1 + Number(adj?.brightness ?? 0);
        const contrast = Number(adj?.contrast ?? 1);
        const saturation = Number(adj?.saturation ?? 1);
        const hue = Number(adj?.hueShift ?? 0);
        try { root.style.transformOrigin = 'center center'; } catch {}
        try {
          root.style.transform = zoom === 1 && x === 0 && y === 0 ? '' : `scale(${zoom}) translate(${x}vw, ${y}vh)`;
        } catch {}
        try {
          root.style.filter = brightness === 1 && contrast === 1 && saturation === 1 && hue === 0
            ? '' : `brightness(${brightness}) contrast(${contrast}) saturate(${saturation}) hue-rotate(${hue}rad)`;
        } catch {}
      }
    } catch {}
    propagateAdjustmentsToSubframes(adj);
  });

  // Propagate the pause state to same-origin subframes (this preload runs
  // in every frame with the same injected token, so the child's setter is
  // reachable and token-valid). Cross-origin frames throw on
  // `contentWindow` access and frames without the preload have no setter:
  // both are caught/skipped here — a documented residual (a cross-origin
  // subframe's media/animations cannot be paused from this frame at all).
  function subframeWindows() {
    const frames = [];
    try { document.querySelectorAll('iframe').forEach((f) => frames.push(f)); } catch {}
    for (const root of [...wiredShadowRoots]) {
      try { root.querySelectorAll('iframe').forEach((f) => frames.push(f)); } catch {}
    }
    return frames;
  }
  function propagatePausedToSubframes(next) {
    for (const frameEl of subframeWindows()) {
      try { frameEl.contentWindow?.__truongpaper_set_paused?.(hostToken, next); } catch {}
    }
  }
  // Notify the property-listener bridge (the platform preload, installed
  // after this playback preload in the same init script) of an accepted
  // host pause/resume so it can deliver
  // `window.wallpaperPropertyListener.setPaused(next)` (round-37).
  // Looked up live at call time (the bridge defines it later in the
  // init script than this file runs) and fully guarded: a missing,
  // throwing-getter or throwing hook must never break the pause sweep.
  // Subframes notify their own bridge through their own
  // `__truongpaper_set_paused` handler above, not through this frame.
  function notifyHostPausedChanged(next) {
    try {
      const notify = window.__truongpaper_host_paused_changed;
      if (typeof notify === 'function') notify(next);
    } catch {}
  }
  // Volume + adjustments propagate exactly like pause (above): a subframe
  // keeping its own defaults would keep its own speed/volume/filter while
  // the parent frame follows the host's.
  function propagateVolumeToSubframes(level) {
    for (const frameEl of subframeWindows()) {
      try { frameEl.contentWindow?.__truongpaper_set_volume?.(hostToken, level); } catch {}
    }
  }
  function propagateAdjustmentsToSubframes(adj) {
    for (const frameEl of subframeWindows()) {
      try { frameEl.contentWindow?.__truongpaper_apply_web_adjustments?.(hostToken, adj); } catch {}
    }
  }
  // Insertion/navigate sync: a frame inserted (or navigated) after the
  // host state was set starts at this preload's defaults (unpaused, rate
  // 1, master volume 0), so apply the current paused/rate/volume/adjustments
  // to it on load (and immediately, for an already-complete frame whose
  // load fired before the observer callback ran). The load listener stays
  // on the element, so later navigations re-sync the same way.
  function applyStateToSubframe(frameEl) {
    try {
      const cw = frameEl.contentWindow;
      if (!cw) return;
      cw.__truongpaper_set_paused?.(hostToken, paused);
      cw.__truongpaper_set_volume?.(hostToken, masterVolume);
      if (lastAdjustments) cw.__truongpaper_apply_web_adjustments?.(hostToken, lastAdjustments);
    } catch {}
  }
  function syncInsertedSubframe(frameEl) {
    if (!frameEl || syncedSubframes.has(frameEl)) return;
    syncedSubframes.add(frameEl);
    // Drop the synced mark when the load-listener install throws
    // (round-40): the mark alone made the failure permanent, so no
    // later sync could ever retry installing the listener.
    try { frameEl.addEventListener('load', () => applyStateToSubframe(frameEl)); } catch {
      try { syncedSubframes.delete(frameEl); } catch {}
    }
    applyStateToSubframe(frameEl);
  }
  function syncInsertedSubframes(node, batchSeen) {
    try {
      // Flat-tree walk: a plain `querySelectorAll('iframe')` on the inserted
      // node stays in its light DOM and misses iframes inside shadow trees
      // in the subtree. Walk the subtree (open shadow roots directly,
      // closed roots through the wired registry) and sync every iframe
      // found by the traversal itself; `syncedSubframes` dedupes repeat
      // visits to a frame element. The walk collects iframes directly
      // (`tagName === 'IFRAME'`), with NO per-node `querySelectorAll`:
      // querying every visited node's descendants re-scanned each subtree
      // per node (quadratic), on top of the child walk that already visits
      // them. `batchSeen`, when the observer callback passes one shared set
      // for the whole batch, additionally dedupes whole-subtree re-walks
      // across records (a subtree reachable from several records in one
      // batch is walked once).
      const seen = batchSeen ?? new Set();
      const stack = [node];
      while (stack.length) {
        const cur = stack.pop();
        if (!cur || (typeof cur !== 'object' && typeof cur !== 'function') || seen.has(cur)) continue;
        seen.add(cur);
        // Per-node guarded `tagName` (round-43): a throwing getter on one
        // node must not abort the whole walk (the outer catch would skip
        // every later node, iframes included). Treat it as a non-iframe
        // and keep walking — the shadow/children legs below are each
        // guarded per node, so this subtree is still reached.
        let tagName;
        try { tagName = cur.tagName; } catch { tagName = undefined; }
        if (tagName === 'IFRAME') syncInsertedSubframe(cur);
        try {
          const root = cur.shadowRoot || closedShadowRoots.get(cur);
          if (root && !seen.has(root)) stack.push(root);
        } catch {}
        try {
          const kids = cur.children ?? cur.childNodes;
          if (kids) for (const kid of kids) stack.push(kid);
        } catch {}
      }
    } catch {}
  }
  defineHostControl('__truongpaper_set_paused', (token, next) => {
    if (!hostToken || token !== hostToken) return;
    if (paused === next) return;
    // Guarded clock reads BEFORE flipping `paused` (round-40): a
    // throwing `realPerfNow`/`realDateNow` used to escape after the
    // flip, latching a half-toggle (every host retry then no-opped
    // behind `paused === next` and the sweep never ran). Compute both
    // timestamps (pause) / the paused delta (thaw) up front instead;
    // a throw falls back to the last value (or 0) so the toggle and
    // its sweep/replay always continue.
    let togglePerf = pausedSincePerf;
    let toggleDate = pausedSinceDate;
    let thawPerfDelta = 0;
    if (next) {
      try {
        const v = realPerfNow();
        togglePerf = typeof v === 'number' && Number.isFinite(v) ? v : (pausedSincePerf ?? 0);
      } catch { togglePerf = pausedSincePerf ?? 0; }
      try {
        const v = realDateNow();
        toggleDate = typeof v === 'number' && Number.isFinite(v) ? v : (pausedSinceDate ?? 0);
      } catch { toggleDate = pausedSinceDate ?? 0; }
    } else if (pausedSincePerf !== null) {
      try {
        const v = realPerfNow();
        thawPerfDelta = typeof v === 'number' && Number.isFinite(v) ? v - pausedSincePerf : 0;
      } catch { thawPerfDelta = 0; }
    }
    paused = next;
    hostToggleSeq += 1;
    propagatePausedToSubframes(next);
    syncMasterNodes();
    if (paused) {
      pausedSincePerf = togglePerf;
      pausedSinceDate = toggleDate;
      // WE calls `setPaused(true)` just before freezing the page: notify
      // the property-listener bridge now (guarded; see
      // `notifyHostPausedChanged`), before timers/media/animations are
      // swept below.
      notifyHostPausedChanged(true);
      freezeTimers();
      // Suspend ALL tracked contexts, not only destination-connected
      // ones (`liveMasterContexts`): an unconnected running context
      // would keep advancing (and sound once connected) through the pause.
      for (const context of liveAllContexts()) {
        // Per-context guard (round-37): a throwing `state`/`suspend`
        // getter, a throwing `addSuspendedContext`, or a synchronously
        // throwing host suspend for ONE context must not abort
        // suspending the remaining contexts or the media/animation
        // pause below. Contexts without a `suspend`
        // (OfflineAudioContext, tracked via a node's `context`) are
        // skipped, not fatal.
        try {
          // Guarded `state` read (round-49, twin of the connect/ctor
          // wraps above): a throwing getter must not skip this
          // context through the outer catch — unknown state reads as
          // running, so the context is still added to the host
          // suspended set and host-suspended (suspending a non-running
          // context is a no-op) instead of sounding through the pause.
          let running;
          try { running = context.state === 'running'; } catch { running = true; }
          if (running && typeof context.suspend === 'function') {
            addSuspendedContext(context);
            callHostSuspend(context).catch(() => {});
          } else if (typeof context.suspend === 'function' && isSuspendedContext(context)) {
            // Suspended-pending re-record (round-56): a thaw resume
            // is still in flight (or the last one failed) — the host
            // record is retained and `state` still reads suspended,
            // so the running leg above skipped this context. Left
            // alone, the pending resume's success would land while
            // host-paused again: its stamp was unchanged (nothing
            // re-recorded), so it dropped the record while the
            // context resumed to running and sounded through the
            // pause, with no record left for any later thaw.
            // Re-record it here (advancing the stamp, so the stale
            // success is stamp-guarded and keeps the fresh record)
            // and re-issue the host suspend, which queues behind
            // the pending resume in a real engine.
            addSuspendedContext(context);
            callHostSuspend(context).catch(() => {});
          }
        } catch {}
      }
      // Per-entry guard (round-40): a throwing native cancel skips
      // only that entry (its handle is still nulled) instead of
      // aborting the remaining cancels and the media/animation pause
      // sweep below.
      for (const frame of frames.values()) {
        try { if (frame.handle !== null) cancelFrame(frame.handle); } catch {}
        frame.handle = null;
      }
      // Pending idle callbacks stay queued (native handles cancelled)
      // until the thaw reschedules them.
      for (const entry of idleCallbacks.values()) unscheduleIdle(entry);
      for (const element of activeMedia) { try { pauseMedia(element); } catch {} }
      // Unguarded, this aborted the rest of the pause sweep
      // (round-32, item 5): a throwing query — or one throwing element
      // — must not skip the detached-park pause or `pauseAnimations`
      // below. Guard the call and each element.
      try {
        document.querySelectorAll('video, audio').forEach((element) => {
          try { pauseMedia(element); } catch {}
        });
      } catch {}
      // Shadow-tree media (round-43): the document query above never
      // reaches inside a shadow root, so query every wired root too —
      // an unpaused shadow-tree element must not sound through the pause.
      for (const root of [...wiredShadowRoots]) {
        try {
          root.querySelectorAll?.('video, audio')?.forEach?.((element) => {
            try { pauseMedia(element); } catch {}
          });
        } catch {}
      }
      // Detached was-playing parks are out of `activeMedia` and out of
      // the document query, but still sounding: pause them here too.
      // `pauseMedia` records the resume intent in `playingMedia`
      // without touching the park, so a later reinsertion (or the
      // thaw's prune converting it to a resume park) still resumes.
      for (const element of liveDetachedPlaying()) { try { pauseMedia(element); } catch {} }
      pauseAnimations();
    } else {
      // Precomputed guarded delta (round-40, see above): a throwing
      // clock read at thaw adds 0 and never blocks the replay below.
      if (pausedSincePerf !== null) pausedAccum += thawPerfDelta;
      pausedSincePerf = null;
      pausedSinceDate = null;
      thawTimers();
      for (const context of liveSuspendedContexts()) {
        // Page-suspended during the pause: the page's own suspend intent
        // wins over the thaw — leave it suspended until the page itself
        // resumes (the wrap clears the page record then). Its host
        // record is dropped here (as the old unconditional clear did):
        // the page record alone now owns the deferred intent. Dead/
        // closed page-suspended refs are pruned below.
        if (isPageSuspendedContext(context)) {
          try { removeSuspendedContext(context); } catch {}
          continue;
        }
        // Retain contexts whose resume FAILED (round-53): the old
        // unconditional `suspendedContexts.clear()` dropped a context
        // whose `resume()` threw synchronously or returned a rejected
        // promise, leaving it suspended forever — the next pause sweep
        // only re-adds RUNNING contexts, so nothing ever retried it.
        // A record is now dropped only on a successful resume: a sync
        // throw (or a throwing `.then`) keeps it, a promise keeps it
        // until it resolves (a rejection keeps it for the next thaw),
        // and a non-promise return is an immediate success. The
        // rejection is consumed by the two-argument `then`, so a
        // failed resume never surfaces as an unhandled rejection.
        // Suspend-generation stamp at resume time (round-54): the
        // success legs below drop the record only if the stamp is
        // unchanged — a re-pause (or any re-recording) since this
        // resume started re-stamped the context, and this stale
        // success must not delete that fresh record.
        const suspendGenerationAtResume = suspendGenerationOf(context);
        // Resume-success settlement (round-56): the stamp covers a
        // re-pause that re-recorded this context while the resume
        // was in flight (the pause sweep's suspended-pending leg
        // re-records it, advancing the stamp) — the stale success
        // then leaves the fresh record alone. If the host is paused
        // again at settle time but the stamp never moved (the sweep
        // could not reach this context), the just-resumed context
        // must not simply drop its record and sound through the
        // pause: re-record and re-suspend it for the next thaw
        // instead. Only an unpaused, stamp-unchanged success drops
        // the record.
        const settleResumeSuccess = () => {
          try {
            if (suspendGenerationOf(context) !== suspendGenerationAtResume) return;
            if (paused) {
              addSuspendedContext(context);
              try { callHostSuspend(context).catch(() => {}); } catch {}
              return;
            }
            removeSuspendedContext(context);
          } catch {}
        };
        let resumeResult;
        try { resumeResult = context.resume(); } catch { continue; }
        try {
          if (resumeResult && typeof resumeResult.then === 'function') {
            resumeResult.then(
              settleResumeSuccess,
              () => { /* failed resume: retained for the next thaw */ },
            );
          } else {
            settleResumeSuccess();
          }
        } catch { /* hostile thenable: retained */ }
      }
      for (const ref of [...pageSuspendedContexts]) {
        const live = derefMasterContext(ref);
        if (!live) {
          pageSuspendedContexts.delete(ref);
          continue;
        }
        // Per-ref guarded `state` read (round-39): a throwing getter on
        // one ref must not abort the thaw before the frame/idle/media/
        // animation replay and the paused-changed notify below. Unknown
        // state skips only this ref (kept tracked — unreadable is not
        // closed, mirroring the round-37 collectors above).
        let closed;
        try { closed = live.state === 'closed'; } catch { continue; }
        if (closed) pageSuspendedContexts.delete(ref);
      }
      // Per-entry guard (round-40): a throwing native rAF in
      // `schedule` skips only that entry instead of aborting the
      // remaining frame reschedules and the idle/media/animation
      // replay below.
      for (const [id, frame] of frames) {
        try { schedule(id, frame); } catch {}
      }
      // Flush queued idle callbacks: reschedule each pending entry
      // natively (their timeout budget starts now, on the thawed page
      // clock, not at the real time they were requested).
      for (const [id, entry] of idleCallbacks) {
        try { scheduleIdle(id, entry); } catch {}
      }
      // Media removed while paused must not be replayed as a detached
      // ghost; drop it (and any stale synchronous `play()` failure)
      // instead of aborting the rest of the thaw. Draining queued
      // observer records first catches a removal whose record was
      // still queued (not yet delivered) at thaw time.
      try { pruneDisconnectedShadowRoots(); } catch {}
      try { pruneDetachedMedia(); } catch {}
      // Pending async-reset clears (emptied/observer legs detected in
      // this same task) land before the thaw replays anything; intent
      // recorded after such a leg has bumped its generation and survives.
      flushAllAsyncResetClears();
      for (const element of [...playingMedia]) {
        // Intent stamps at iteration entry (round-56): captured
        // before any page-code-running read in the replay below, for
        // the per-element catch — the replay's own mid-body stamps
        // (round-54/55) are scoped inside the try and cannot be
        // consulted there.
        let genAtThaw = 0;
        let playGenAtThaw = 0;
        try {
          const entryState = mediaIntentStates.get(element);
          genAtThaw = entryState?.gen || 0;
          playGenAtThaw = entryState?.playGen || 0;
        } catch {}
        try {
          // Ended-deferred restart (round-45): the deferred intent
          // was recorded by a `play()` issued while ended, and the
          // element is still ended at thaw — seek to 0 first so the
          // replay restarts the resource (a plain `play()` at the
          // end position would stay ended/spent), then play. The
          // seek is guarded separately: a throwing seek must not
          // skip the play (native `play()` on an ended element
          // restarts in real engines). Ended media WITHOUT that
          // recorded intent stays skipped, exactly as before. The
          // flag is consumed here so it can never fire twice.
          const state = mediaIntentStates.get(element);
          const restartEnded = !!state?.endedDeferredRestart;
          if (state) state.endedDeferredRestart = false;
          // Ended read guarded, unknown = not-ended (round-47): a
          // throwing `ended` getter previously fell into the outer
          // catch, which cleared the deferred intent — after the
          // restart flag above was already consumed — losing the
          // replay entirely. Unknown reads as not-ended, so the
          // element still replays (native `play()` on an actually-ended
          // element restarts in real engines; the seek above is only
          // the belt-and-braces for a *known* ended read).
          let ended = false;
          try { ended = element.ended; } catch { ended = false; }
          // Play-generation stamp at replay time (round-54): the
          // rejection cleanup below drops the element from
          // `activeMedia` only if the stamp is unchanged — a deferred
          // `play()` recorded while this replay was in flight (a
          // re-pause + page play bumps `playGen` and re-tracks the
          // element) supersedes this replay, and its stale rejection
          // must not drop the freshly tracked element.
          const playGenAtReplay = state?.playGen || 0;
          // Intent-generation stamp at replay time (round-55): the
          // SUCCESS removal below drops the element from
          // `playingMedia` only if BOTH stamps are unchanged — a
          // fresh intent recorded while this replay was in flight (a
          // re-pause sweep's `pauseMedia` bumps `gen` only; a deferred
          // page `play()` bumps both) supersedes this replay and must
          // survive for the next thaw. The old unconditional
          // `playingMedia.clear()` after this loop wiped any such
          // fresh intent recorded during ANY replay, leaving the
          // element natively paused with no resume intent at all.
          const genAtReplay = state?.gen || 0;
          const removeReplayedIntentIfCurrent = () => {
            try {
              const current = mediaIntentStates.get(element);
              if (((current?.gen) || 0) === genAtReplay
                && ((current?.playGen) || 0) === playGenAtReplay) playingMedia.delete(element);
            } catch {}
          };
          if (restartEnded && ended) {
            try { element.currentTime = 0; } catch {}
            // Rejection cleanup (round-53): a rejected thaw replay
            // (autoplay policy, an own-property `play` double bypassing
            // the prototype wrap's rejection leg) must drop the element
            // from `activeMedia` with its spent intent, instead of
            // leaving it tracked for every later volume/rate sweep —
            // mirroring the wrapped play()'s rejection leg above.
            element.play()?.catch(() => {
              try {
                if (((mediaIntentStates.get(element))?.playGen || 0) === playGenAtReplay) activeMedia.delete(element);
              } catch {}
            });
            // Reached only on a synchronous (non-throwing) replay:
            // drop the spent intent stamp-checked (round-55, above).
            removeReplayedIntentIfCurrent();
          } else if (!ended) {
            element.play()?.catch(() => {
              try {
                if (((mediaIntentStates.get(element))?.playGen || 0) === playGenAtReplay) activeMedia.delete(element);
              } catch {}
            });
            removeReplayedIntentIfCurrent();
          } else {
            // Ended without a deferred-restart intent: the replay is
            // skipped and the intent is spent (round-49), but no
            // `ended` event will refire to drop this element from
            // `activeMedia` — delete it here, mirroring the
            // ended-reattach cleanup, instead of leaving it tracked
            // for every later volume/rate sweep. The spent intent is
            // dropped stamp-checked too (round-55): a fresh intent
            // recorded during the reads above supersedes this skip.
            activeMedia.delete(element);
            removeReplayedIntentIfCurrent();
          }
        } catch {
          // Stamp-checked clear (round-56, mirroring the success
          // removal in the loop above): only drop the deferred
          // intent when BOTH entry stamps are unchanged — a fresh
          // intent recorded while this replay was throwing (a
          // re-pause sweep's `pauseMedia` bumps `gen`; a deferred
          // page `play()` bumps both) supersedes it and must survive
          // for the next thaw. The old unconditional clear wiped the
          // fresh intent along with the spent one.
          try {
            const current = mediaIntentStates.get(element);
            if ((((current?.gen) || 0) === genAtThaw)
                && (((current?.playGen) || 0) === playGenAtThaw)) clearDeferredPlay(element);
          } catch {}
        }
      }
      // No unconditional `playingMedia.clear()` (round-55): each
      // replayed element's intent was removed stamp-checked inside
      // the loop above, so intents recorded DURING this thaw (a
      // re-pause sweep, a deferred page play) survive in
      // `playingMedia` for the next thaw instead of being wiped.
      // Per-animation guard: a stale entry whose `play()` throws (e.g.
      // `timeline === null` while paused, permitted by the seek traps)
      // must not abort the loop — remaining animations, SMIL resume and
      // trap unwrapping below still have to run, and the stale entry is
      // dropped so every later thaw does not re-throw it.
      for (const animation of [...runningAnimations]) {
        // Pause-generation stamp at replay time (round-56): captured
        // before the `playState` read and `play()` below, both of
        // which can run page code that re-pauses the host and
        // re-records this animation (new stamp). The record is
        // dropped only if the stamp is unchanged — and there is no
        // unconditional clear after this loop anymore, so records
        // for animations re-paused or newly recorded DURING the
        // thaw survive for the next thaw instead of being wiped.
        const generationAtReplay = animationPauseGenerationOf(animation);
        const dropReplayedAnimationIfCurrent = () => {
          try {
            if (animationPauseGenerationOf(animation) === generationAtReplay) runningAnimations.delete(animation);
          } catch {}
        };
        // Guarded `playState` read (round-50): a throwing getter used
        // to fall into the catch below, dropping the animation without
        // resuming it. Membership in `runningAnimations` at thaw is
        // itself the evidence this animation was running when the
        // host paused it, so an UNKNOWN (throwing) read resumes with
        // `play()` exactly like a known `'paused'` — only a readable
        // non-paused state skips the resume. A throwing `play()`
        // still drops only this entry (stamp-checked, round-56).
        let playState;
        let playStateKnown = true;
        try { playState = animation.playState; } catch { playStateKnown = false; }
        if (!playStateKnown || playState === 'paused') {
          try {
            animation.play();
            dropReplayedAnimationIfCurrent();
          } catch {
            dropReplayedAnimationIfCurrent();
          }
        } else {
          // Already running (or finished/idle): no replay needed and
          // the spent record is dropped — stamp-checked, so a
          // re-pause during the `playState` read above keeps its
          // fresh record for the next thaw.
          dropReplayedAnimationIfCurrent();
        }
      }
      // No unconditional `runningAnimations.clear()` (round-56): each
      // replayed animation's record was dropped stamp-checked inside
      // the loop above, so records (re-)created during this thaw
      // survive for the next one.
      // SMIL timelines the host paused (not WAAPI `Animation`s): restore
      // each timeline's frozen clock, unpause, and re-arm rate-stepping.
      try { resumeSmilAnimations(); } catch {}
      try { unwrapAnimationPauses(); } catch {}
      // WE calls `setPaused(false)` right after resuming: notify the
      // property-listener bridge only once the thaw above has replayed
      // media/animations and unwrapped the traps (guarded; see
      // `notifyHostPausedChanged`).
      notifyHostPausedChanged(false);
    }
  });
})();
