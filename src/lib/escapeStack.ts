// src/lib/escapeStack.ts
// Layers (modals, confirm dialogs) that close on Escape. Only the newest layer reacts, so one
// key press never closes two of them, whatever order their document listeners were added in.
const layers: symbol[] = [];

// Queued modal layers (useModalFocus batches same-commit pushes and flushes
// them tree-ordered on a microtask) must land BEFORE any direct passive
// push: a passive-effect layer (menu/dropdown) pushed in the same commit
// would otherwise sit UNDER the modal tokens the later flush assigns, so
// Escape closed the modal instead of the newer passive layer. The hook is
// registered by useModalFocus; the flushing guard keeps the flush's own
// pushes from re-entering it.
//
// Tree-order insertion (R23): the flush hook receives the direct pusher's
// token + anchor element. A direct pusher that is an ANCESTOR of a queued
// descendant layer (e.g. the details drawer, whose layout effect pushes
// directly while a descendant modal queued earlier in the same commit —
// layout effects run descendant-first) must land BELOW that descendant,
// not on top merely because it flushed the queue first. The hook inserts
// the direct token before the first flushed layer whose element follows
// the anchor in tree order; with no anchor (legacy callers) the direct
// token keeps the old on-top behaviour.
let prePushFlush: ((directToken: symbol, anchor: Element | null) => void) | null = null;
let flushingPrePush = false;

// Push-sequence tracking (R25): every layer placed in the stack gets a
// monotonic push seq. A synchronous batch (one commit / one event turn,
// ended by a microtask checkpoint) remembers the seq in force when it
// began: direct layers pushed during the batch — including a descendant
// direct layer pushed BEFORE its ancestor modal queued in the same commit
// (layout effects run descendant-first) — carry seqs ABOVE that start.
// A queued modal flushed at batch end must slot BELOW those same-batch
// direct layers (the descendant owns Escape first), not append above
// everything merely because the flush ran last.
const layerSeqByToken = new Map<symbol, number>();
/** Anchor element per token (the pusher's own element, when known): a
 *  queued modal flushed at batch end slots against same-batch DIRECT
 *  layers by TREE POSITION relative to these anchors, not blindly below
 *  every one of them. */
const layerAnchorByToken = new Map<symbol, Element | null>();
const composedParentOf = (node: Element): Element | null => {
  try {
    const slot = (node as HTMLElement).assignedSlot as Element | null | undefined;
    if (slot) return slot;
  } catch { /* fall through */ }
  try { if (node.parentElement) return node.parentElement; } catch { /* fall through to host */ }
  try {
    const rootNode = node.getRootNode() as ShadowRoot | null;
    return rootNode && 'host' in rootNode ? rootNode.host : null;
  } catch { return null; }
};
/** Depth cap for composed-ancestor walks (mirrors useModalFocus's
 *  MAX_ANCESTOR_WALK_DEPTH): a seen-set alone cannot stop a hostile
 *  fixture whose parent/slot getters fabricate a fresh element per
 *  read (never repeating identity). */
const MAX_COMPOSED_WALK_DEPTH = 1000;
const composedContainsEl = (ancestor: Element, el: Element): boolean => {
  let node: Element | null = el;
  const seen = new Set<Element>();
  let depth = 0;
  while (node && !seen.has(node) && depth < MAX_COMPOSED_WALK_DEPTH) {
    if (node === ancestor) return true;
    seen.add(node);
    depth += 1;
    node = composedParentOf(node);
  }
  return false;
};
/** The topmost composed ancestor of `el` (its flat-tree root element). */
const topmostComposedAncestorEl = (el: Element): Element => {
  let node: Element = el;
  const seen = new Set<Element>();
  let depth = 0;
  for (;;) {
    if (seen.has(node) || depth >= MAX_COMPOSED_WALK_DEPTH) return node;
    seen.add(node);
    depth += 1;
    const parent = composedParentOf(node);
    if (!parent || parent === node) return node;
    node = parent;
  }
};
/** Node cap for descent walks (mirrors useModalFocus): a seen-set stops
 *  cycles but not a hostile fixture fabricating a fresh element per read
 *  (unbounded breadth) — past this many visited nodes the walk stops,
 *  keeping the prefix already collected. */
const MAX_FLAT_NODES = 10000;
/** Every element of the flat (composed) tree under `root`, in flat-tree
 *  order: assigned nodes for slots, shadow-root children for hosts, light
 *  children otherwise (mirrors useModalFocus's flatElements). Descent is
 *  capped in depth (MAX_COMPOSED_WALK_DEPTH) and node count so a hostile
 *  tree cannot freeze tree-order comparisons. */
const flatElementsList = (root: Element): Element[] => {
  const out: Element[] = [];
  const seen = new Set<Element>();
  const visit = (node: Element, depth: number): void => {
    if (seen.has(node) || depth > MAX_COMPOSED_WALK_DEPTH || out.length >= MAX_FLAT_NODES) return;
    seen.add(node);
    out.push(node);
    const el = node as HTMLElement;
    // Per-element guarded (round-48 parity with collectFocusable): a
    // throwing tagName/assignedNodes/nodeType read skips only this
    // position instead of aborting the whole flat walk.
    let tagName = '';
    try { tagName = el.tagName; } catch { tagName = ''; }
    if (tagName === 'SLOT') {
      let assigned: Node[] = [];
      try {
        const slot = el as unknown as HTMLSlotElement;
        if (typeof slot.assignedNodes === 'function') assigned = slot.assignedNodes({ flatten: true });
      } catch { assigned = []; }
      if (!Array.isArray(assigned)) assigned = [];
      if (assigned.length > 0) {
        for (const child of assigned) {
          if (out.length >= MAX_FLAT_NODES) return;
          let isElementChild = false;
          try { isElementChild = child.nodeType === 1; } catch { isElementChild = false; }
          if (isElementChild) {
            try { visit(child as Element, depth + 1); } catch { /* skip the unreadable assigned node */ }
          }
        }
        return;
      }
    }
    let shadow: ShadowRoot | null = null;
    try { shadow = el.shadowRoot ?? null; } catch { shadow = null; }
    if (shadow) {
      let shadowKids: Element[] = [];
      try { shadowKids = [...shadow.children]; } catch { shadowKids = []; }
      for (const child of shadowKids) {
        if (out.length >= MAX_FLAT_NODES) return;
        try { visit(child, depth + 1); } catch { /* skip the unreadable shadow child */ }
      }
      return;
    }
    let kids: Element[] = [];
    try { kids = [...el.children]; } catch { kids = []; }
    if (!Array.isArray(kids)) kids = [];
    for (const child of kids) {
      if (out.length >= MAX_FLAT_NODES) return;
      try { visit(child, depth + 1); } catch { /* skip the unreadable child */ }
    }
  };
  visit(root, 0);
  return out;
};
/** Tree-order comparison (negative = `a` before/below `b`); disconnected
 *  pairs fall back to composed-tree ancestry (shadow-host chain), and truly
 *  incomparable pairs report 0 ("no opinion" — callers decide by seq). */
const compareTreeOrder = (a: Element, b: Element): number => {
  if (a === b) return 0;
  try {
    const pos = a.compareDocumentPosition(b);
    const disconnected = typeof Node !== 'undefined' ? Node.DOCUMENT_POSITION_DISCONNECTED : 1;
    if (pos & disconnected) {
      if (composedContainsEl(a, b)) return -1;
      if (composedContainsEl(b, a)) return 1;
      // Non-ancestor disconnected pairs (e.g. siblings in different shadow
      // trees): resolve by FLAT-TREE position under their shared composed
      // root instead of reporting 0 — seq-only fallback decided contrary
      // to tree order there (hosts' document positions order the shadow
      // contents in the flat tree). Mirrors useModalFocus's
      // compareElementsTreeOrder.
      try {
        const topA = topmostComposedAncestorEl(a);
        const topB = topmostComposedAncestorEl(b);
        if (topA === topB) {
          const flat = flatElementsList(topA);
          const ia = flat.indexOf(a);
          const ib = flat.indexOf(b);
          if (ia >= 0 && ib >= 0 && ia !== ib) return ia < ib ? -1 : 1;
        }
      } catch { /* truly incomparable */ }
      return 0;
    }
    if (pos & Node.DOCUMENT_POSITION_PRECEDING) return 1;
    if (pos & Node.DOCUMENT_POSITION_FOLLOWING) return -1;
  } catch { /* not comparable */ }
  return 0;
};
let layerPushSeq = 0;
let layerBatchActive = false;
let layerBatchStartSeq = 0;
let layerBatchFlushed = false;
let layerBatchGeneration = 0;
/** Synchronous-turn tracking for tree-slotting DIRECT pushes (pushEscapeLayer):
 *  the seq in force when the current turn (bounded by the batch microtask
 *  checkpoint) began. Unlike layerBatchStartSeq, a turn is NOT restarted by
 *  an intervening flush — layers placed by an intervening direct push or a
 *  passive-effect flush during this turn (a descendant modal flushed before
 *  its ancestor's direct push) still carry seqs above the turn start, so a
 *  later ancestor direct push can slot against ALL of them by tree order. */
let layerTurnStartSeq = 0;
let layerTurnActive = false;
const beginEscapeLayerTurn = (): void => {
  if (layerTurnActive) return;
  layerTurnActive = true;
  layerTurnStartSeq = layerPushSeq;
};
const beginEscapeLayerBatch = (): void => {
  // A batch already SERVED by a flush is over: the next queue/push starts a
  // fresh batch anchored at the current seq. Without this, two modals
  // opened in separate commits within one synchronous turn (no microtask
  // checkpoint between) shared one batch start and the second modal
  // slotted below the first instead of on top.
  if (layerBatchActive && !layerBatchFlushed) return;
  layerBatchActive = true;
  layerBatchFlushed = false;
  layerBatchStartSeq = layerPushSeq;
  const generation = ++layerBatchGeneration;
  const endBatch = (): void => {
    if (generation !== layerBatchGeneration) return;
    layerBatchActive = false;
    layerBatchFlushed = false;
    layerTurnActive = false;
  };
  // Guarded scheduling: a throwing queueMicrotask/Promise stub must
  // clear the batch latch instead of leaving layerBatchActive stuck
  // (every later queue would join a batch whose end never fires).
  // Fallback chain: queueMicrotask → Promise.then → endBatch() now.
  let scheduled = false;
  try {
    if (typeof queueMicrotask === 'function') { queueMicrotask(endBatch); scheduled = true; }
  } catch { scheduled = false; }
  if (!scheduled) {
    try { void Promise.resolve().then(endBatch); scheduled = true; } catch { scheduled = false; }
  }
  if (!scheduled) endBatch();
};

/** The push seq in force when the current synchronous batch began (starting
 *  a batch if none is active). Queued layers capture this at queue time so
 *  their flush can slot below same-batch direct pushes. */
export const captureEscapeLayerBatchStart = (): number => {
  beginEscapeLayerTurn();
  beginEscapeLayerBatch();
  return layerBatchStartSeq;
};

/** Mints the next push seq WITHOUT placing a token: queued layers claim
 *  their seq at QUEUE time (the push attempt), interleaved correctly with
 *  direct pushes that land before the flush — a seq minted at flush would
 *  always exceed every direct seq, making the incomparable-anchor seq
 *  comparison in `pushEscapeLayerBelowNewerThan` dead and landing the
 *  queued modal above same-batch direct layers it should sit below. */
export const mintEscapeLayerPushSeq = (): number => ++layerPushSeq;

/** Places a token created by a queued-layer flush (useModalFocus): below the
 *  first pre-existing layer pushed after `batchStartSeq` (same-batch direct
 *  layers), above everything older; `alreadyPlaced` (tokens this same flush
 *  already placed) never counts as the boundary, so the batch's tokens keep
 *  their sorted relative order while all landing below the boundary.
 *  `queuedSeq` is the seq minted at queue time (see above); callers that
 *  omit it keep the legacy flush-time mint. `preMintedToken` lets the
 *  flush assign the token to its entry BEFORE placement (and retry with
 *  the same token, de-duped above, instead of a phantom duplicate). */
export const pushEscapeLayerBelowNewerThan = (batchStartSeq: number, alreadyPlaced: ReadonlySet<symbol>, anchor?: Element | null, queuedSeq?: number, preMintedToken?: symbol): symbol => {
  // A pre-minted token (the flush assigns it BEFORE placement, so a
  // throwing assign never leaves a placed-but-unowned token behind)
  // is placed here; a retry carrying the same token de-dupes instead
  // of minting a duplicate phantom layer.
  const token = preMintedToken ?? Symbol('escape-layer');
  if (layers.includes(token)) return token;
  layerSeqByToken.set(token, queuedSeq !== undefined && Number.isFinite(queuedSeq) ? queuedSeq : ++layerPushSeq);
  layerAnchorByToken.set(token, anchor ?? null);
  layerBatchFlushed = true;
  // Slot by TREE POSITION against same-batch direct layers: below the
  // first such layer that follows this queued layer in tree order, above
  // those that precede it. Without an anchor (or against an anchorless
  // direct layer) the queued token keeps the old below-every-same-batch
  // behaviour; tokens this same flush already placed never count as the
  // boundary.
  let at = -1;
  for (let i = 0; i < layers.length; i += 1) {
    const t = layers[i];
    if (alreadyPlaced.has(t)) continue;
    // Ancestor-anchor containment hedge (round-51, pushEscapeLayer parity):
    // a queued ANCESTOR layer slots BELOW an already-open DESCENDANT layer
    // it composed-contains — even one pushed in an EARLIER turn (seq <=
    // batchStartSeq, which the same-batch scan below would skip): tree
    // ancestry outranks push chronology for containment, so Escape reaches
    // the open descendant menu/layer before this ancestor modal.
    if (anchor) {
      const containedAnchor = layerAnchorByToken.get(t) ?? null;
      if (containedAnchor && containedAnchor !== anchor && composedContainsEl(anchor, containedAnchor)) { at = i; break; }
    }
    if ((layerSeqByToken.get(t) ?? 0) <= batchStartSeq) continue;
    if (!anchor) {
      // No anchor to tree-order against: seq decides (earlier queued push
      // slots below the later direct push; a later queued push stays above
      // this direct layer and keeps scanning) instead of blindly taking
      // the first same-batch direct layer as the boundary.
      const queuedSeqForNullAnchor = layerSeqByToken.get(token) ?? Number.POSITIVE_INFINITY;
      const directSeqForNullAnchor = layerSeqByToken.get(t) ?? 0;
      if (queuedSeqForNullAnchor < directSeqForNullAnchor) { at = i; break; }
      continue;
    }
    const directAnchor = layerAnchorByToken.get(t) ?? null;
    if (!directAnchor) {
      // Anchorless DIRECT layer: no tree order to compare, so seq decides
      // (mirror the no-anchor path above) instead of an unconditional
      // boundary — a queued push minted AFTER this direct layer must stay
      // above it, not slot below it merely because the direct layer has
      // no anchor.
      const queuedSeqForAnchorless = layerSeqByToken.get(token) ?? Number.POSITIVE_INFINITY;
      const directSeqForAnchorless = layerSeqByToken.get(t) ?? 0;
      if (queuedSeqForAnchorless < directSeqForAnchorless) { at = i; break; }
      continue;
    }
    const cmp = compareTreeOrder(anchor, directAnchor);
    if (cmp < 0) { at = i; break; }
    if (cmp === 0) {
      // Incomparable (disconnected) pair: seq order (earlier push below the
      // later) instead of the old constant below-every-direct behaviour.
      const queuedSeq = layerSeqByToken.get(token) ?? Number.POSITIVE_INFINITY;
      const directSeq = layerSeqByToken.get(t) ?? 0;
      if (queuedSeq < directSeq) { at = i; break; }
    }
  }
  if (at >= 0) layers.splice(at, 0, token);
  else layers.push(token);
  return token;
};

/** Registers the queued-layer flush run before every direct push. */
export const setEscapeLayerPrePushFlush = (flush: ((directToken: symbol, anchor: Element | null) => void) | null): void => { prePushFlush = flush; };

/** A snapshot of the layer stack in bottom-to-top order (for restore-target
 *  resolution in useModalFocus: which still-open scope is on top). */
export const escapeLayerOrder = (): symbol[] => [...layers];

/** Inserts `token` directly below `before` in the stack (no-op if `before`
 *  is gone or `token` is already placed). Used by the flush hook to slot an
 *  ancestor direct pusher under the descendant layers it flushed. */
export const insertEscapeLayerBefore = (token: symbol, before: symbol): boolean => {
  if (layers.includes(token)) return false;
  const at = layers.indexOf(before);
  if (at < 0) return false;
  layers.splice(at, 0, token);
  return true;
};

/** Registers a layer and returns its token. `anchor` (the pusher's own
 *  element, when known) lets a queued-layer flush slot this token at its
 *  tree-order position relative to the layers it flushes. */
export const pushEscapeLayer = (anchor?: Element | null): symbol => {
  beginEscapeLayerTurn();
  const turnStartSeq = layerTurnStartSeq;
  beginEscapeLayerBatch();
  const token = Symbol('escape-layer');
  layerSeqByToken.set(token, ++layerPushSeq);
  layerAnchorByToken.set(token, anchor ?? null);
  // Tokens the pre-push flush placed during THIS push (the queued batch it
  // flushed): the slotting below must consider them even across a turn
  // boundary (the hook's tree-order insertion is their criterion).
  let flushedTokens: ReadonlySet<symbol> = new Set();
  if (prePushFlush && !flushingPrePush) {
    const layersBeforeFlush = new Set(layers);
    flushingPrePush = true;
    try { prePushFlush(token, anchor ?? null); } catch { /* a flush failure must not lose this layer */ } finally { flushingPrePush = false; }
    // The flush hook may have inserted the token below a flushed layer.
    // Do NOT return it there: that insertion only compared against the
    // FLUSHED layers, bypassing pre-existing same-turn layers sitting
    // BELOW the flushed token (this token would land above them even
    // when its anchor follows theirs — wrong Escape order). Lift it back
    // out and let the tree-slotting below re-place it at the earliest
    // correct index over ALL layers (flushed, same-turn, containment).
    const insertedAt = layers.indexOf(token);
    if (insertedAt >= 0) layers.splice(insertedAt, 1);
    flushedTokens = new Set(layers.filter((t) => !layersBeforeFlush.has(t)));
  }
  // Tree-slot against ALL existing same-turn layers by anchor tree order —
  // not only the layers THIS push's pre-push hook flushed: an intervening
  // direct push or passive-effect flush may already have placed a
  // descendant modal first (the queue this push flushes is then empty, so
  // the hook above slots nothing), and appending this ancestor on top
  // would make Escape close the ancestor before the descendant. Insert
  // below the first same-turn layer whose anchor follows ours; layers
  // from earlier turns keep chronological order (a later-turn direct
  // push lands above them), and incomparable/anchorless pairs keep seq
  // order (they stay below this newest token).
  if (anchor) {
    // Earliest-index slotting over BOTH criteria in a single bottom-up pass:
    // insert below the first existing layer that either (a) is same-turn and
    // follows this anchor in tree order, or (b) is composed-CONTAINED by
    // this anchor (the cross-turn ancestor hedge: a drawer opening around
    // an already-open descendant modal slots below that descendant — tree
    // ancestry outranks push chronology for containment). Running (a) to
    // completion first returned before (b) could claim an EARLIER index, so
    // an older contained descendant below a newer same-turn layer was
    // wrongly left above this token.
    for (let i = 0; i < layers.length; i += 1) {
      const t = layers[i];
      const existingAnchor = layerAnchorByToken.get(t) ?? null;
      if (!existingAnchor || existingAnchor === anchor) continue;
      const sameTurn = (layerSeqByToken.get(t) ?? 0) > turnStartSeq;
      if (flushedTokens.has(t) && compareTreeOrder(anchor, existingAnchor) < 0) {
        layers.splice(i, 0, token);
        return token;
      }
      if (sameTurn && compareTreeOrder(anchor, existingAnchor) < 0) {
        layers.splice(i, 0, token);
        return token;
      }
      if (composedContainsEl(anchor, existingAnchor)) {
        layers.splice(i, 0, token);
        return token;
      }
    }
  }
  layers.push(token);
  return token;
};
/** The anchor element registered for `token` (null for anchorless layers
 *  or unknown tokens): lets useModalFocus's focus tracker treat focus
 *  inside a direct layer's anchor territory as inside that layer. */
export const escapeLayerAnchor = (token: symbol): Element | null => layerAnchorByToken.get(token) ?? null;
export const popEscapeLayer = (token: symbol) => { const i = layers.indexOf(token); if (i >= 0) layers.splice(i, 1); layerSeqByToken.delete(token); layerAnchorByToken.delete(token); };
export const isTopEscapeLayer = (token: symbol) => layers[layers.length - 1] === token;
/** True when a layer registered after `token` is still open (a newer dialog). */
export const hasNewerEscapeLayer = (token: symbol): boolean => {
  const at = layers.indexOf(token);
  return at >= 0 && at < layers.length - 1;
};
