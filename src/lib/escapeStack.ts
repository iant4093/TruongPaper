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
let prePushFlush: (() => void) | null = null;
let flushingPrePush = false;

/** Registers the queued-layer flush run before every direct push. */
export const setEscapeLayerPrePushFlush = (flush: (() => void) | null): void => { prePushFlush = flush; };

/** Registers a layer and returns its token. */
export const pushEscapeLayer = (): symbol => {
  if (prePushFlush && !flushingPrePush) {
    flushingPrePush = true;
    try { prePushFlush(); } catch { /* a flush failure must not lose this layer */ } finally { flushingPrePush = false; }
  }
  const token = Symbol('escape-layer');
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
