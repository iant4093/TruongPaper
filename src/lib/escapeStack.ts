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
let layerPushSeq = 0;
let layerBatchActive = false;
let layerBatchStartSeq = 0;
let layerBatchFlushed = false;
let layerBatchGeneration = 0;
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
  };
  if (typeof queueMicrotask === 'function') queueMicrotask(endBatch);
  else void Promise.resolve().then(endBatch);
};

/** The push seq in force when the current synchronous batch began (starting
 *  a batch if none is active). Queued layers capture this at queue time so
 *  their flush can slot below same-batch direct pushes. */
export const captureEscapeLayerBatchStart = (): number => {
  beginEscapeLayerBatch();
  return layerBatchStartSeq;
};

/** Places a token created by a queued-layer flush (useModalFocus): below the
 *  first pre-existing layer pushed after `batchStartSeq` (same-batch direct
 *  layers), above everything older; `alreadyPlaced` (tokens this same flush
 *  already placed) never counts as the boundary, so the batch's tokens keep
 *  their sorted relative order while all landing below the boundary. */
export const pushEscapeLayerBelowNewerThan = (batchStartSeq: number, alreadyPlaced: ReadonlySet<symbol>): symbol => {
  const token = Symbol('escape-layer');
  layerSeqByToken.set(token, ++layerPushSeq);
  layerBatchFlushed = true;
  const at = layers.findIndex((t) => !alreadyPlaced.has(t) && (layerSeqByToken.get(t) ?? 0) > batchStartSeq);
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
  beginEscapeLayerBatch();
  const token = Symbol('escape-layer');
  layerSeqByToken.set(token, ++layerPushSeq);
  if (prePushFlush && !flushingPrePush) {
    flushingPrePush = true;
    try { prePushFlush(token, anchor ?? null); } catch { /* a flush failure must not lose this layer */ } finally { flushingPrePush = false; }
    // The flush hook may have inserted the token at its tree position;
    // otherwise it lands on top, above everything it flushed.
    if (!layers.includes(token)) layers.push(token);
    return token;
  }
  layers.push(token);
  return token;
};
export const popEscapeLayer = (token: symbol) => { const i = layers.indexOf(token); if (i >= 0) layers.splice(i, 1); layerSeqByToken.delete(token); };
export const isTopEscapeLayer = (token: symbol) => layers[layers.length - 1] === token;
/** True when a layer registered after `token` is still open (a newer dialog). */
export const hasNewerEscapeLayer = (token: symbol): boolean => {
  const at = layers.indexOf(token);
  return at >= 0 && at < layers.length - 1;
};
