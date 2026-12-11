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
  const token = Symbol('escape-layer');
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
export const popEscapeLayer = (token: symbol) => { const i = layers.indexOf(token); if (i >= 0) layers.splice(i, 1); };
export const isTopEscapeLayer = (token: symbol) => layers[layers.length - 1] === token;
/** True when a layer registered after `token` is still open (a newer dialog). */
export const hasNewerEscapeLayer = (token: symbol): boolean => {
  const at = layers.indexOf(token);
  return at >= 0 && at < layers.length - 1;
};
