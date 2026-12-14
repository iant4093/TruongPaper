// src/store/feedback.ts
// One place for "something happened" feedback: toasts (bottom center, auto-dismiss, optional
// Undo) and a promise-based confirm dialog for destructive actions.
import { create } from 'zustand';

export type ToastTone = 'info' | 'success' | 'error';

export interface Toast {
  id: number;
  message: string;
  tone: ToastTone;
  /** Shows an Undo button; the toast closes once it is pressed. */
  undo?: () => void | Promise<void>;
}

export interface ConfirmRequest {
  id: number;
  title: string;
  message?: string;
  confirmLabel: string;
  resolve: (ok: boolean) => void;
}

/** How long a toast stays: errors get longer so they can be read. */
export const TOAST_MS = 4000;
export const TOAST_ERROR_MS = 8000;

interface FeedbackState {
  toasts: Toast[];
  confirm: ConfirmRequest | null;
  /** Questions waiting for the visible confirm, in arrival order (store state so an
   *  external `setState` reset cannot orphan them outside zustand). */
  confirmQueue: ConfirmRequest[];
  push: (toast: Omit<Toast, 'id' | 'tone'> & { tone?: ToastTone }) => number;
  dismiss: (id: number) => void;
  ask: (request: Omit<ConfirmRequest, 'id' | 'resolve'>) => Promise<boolean>;
  /** `id` is required: an answer aimed at a specific prompt must never resolve another. */
  answer: (ok: boolean, id: number) => void;
}

let nextId = 1;
const MAX_TOASTS = 3;
/** Hard bound so protecting Undo toasts can never grow the list without limit. */
const HARD_MAX_TOASTS = MAX_TOASTS * 3;

/** Per-ask settlement tokens: every `ask()` mints a unique token object and
 *  settlement is keyed by that token, never by the bare numeric id alone. A
 *  foreign entry seeded with a colliding/future id therefore cannot poison a
 *  later ask's settled record (the old bare-id set recorded the fake id and the
 *  real ask at that id could then never settle). `ask()` also clears any
 *  pre-existing token/settled record for its freshly allocated id before
 *  installing its own. */
const settledConfirmTokens = new Set<object>();
/** Tokens whose publishing `ask()` is still in flight (`publishAskConfirm`
 *  pins its token until it returns). The reset subscription must NOT prune a
 *  pinned settled token (or its id registration): a subscriber answering
 *  sync during the publish notification settles the token and removes the
 *  entry in a nested set, and a LATER listener in that same outer
 *  notification pushing a toast produces an intervening notification where
 *  the token is in neither `prev` nor the present state — the plain
 *  prev-or-present retention would prune the tombstone before the publish's
 *  post-publish settled-check runs, and the ask would republish as a phantom
 *  prompt. Pinning until the publish completes closes that window; the pin
 *  is released in `publishAskConfirm`'s wrapper `finally`, after which the
 *  next notification prunes normally. */
const pinnedConfirmTokens = new Set<object>();
/** Raw promise resolvers keyed by the per-ask token (see above), captured at
 *  `ask()` creation. Settling goes ONLY through this map (never through a
 *  foreign entry's `resolve`), so a mutated published/cloned entry cannot
 *  throw into — or hijack — the settle path. Entries are deleted as soon as
 *  their token settles. The id -> token map exists only to resolve the token
 *  for the CURRENT published entry object (identity first, via the WeakMap);
 *  settling a token with no registered resolver records nothing. */
const rawResolversByToken = new Map<object, (ok: boolean) => void>();
const tokenByConfirmId = new Map<number, object>();
/** Every unsettled token whose ask has begun publishing (registered by
 *  `publishAskConfirm`, and by queue snapshots that observe the token), keyed
 *  to its id, deleted the moment the token settles. This is the token-set
 *  tracking behind the incomplete-snapshot orphan settle: when a queue
 *  snapshot is partial (its iterator threw after yielding a prefix), the
 *  suffix tokens are invisible to that snapshot — but they are still here,
 *  so the publish/subscription that removes them can settle them `false`
 *  instead of leaving their asks hanging forever. */
const knownUnsettledConfirmTokens = new Map<object, number>();
const tokenByConfirmEntry = new WeakMap<object, object>();
/** Bumped on every store notification (see the reset subscription below), so
 *  `ask`/`answer` can detect a reentrant change made while they computed
 *  their queue snapshot and recompute from the then-current state instead of
 *  publishing a stale queue over it. */
let confirmStateVersion = 0;

/** Resilience guards: zustand applies state before notifying subscribers, so a throwing
 *  subscriber (or null/foreign entries seeded by an external `setState`, including
 *  entries whose getters throw) must never cascade into the store action that
 *  published it.
 *  RESIDUAL: a throwing EXTERNAL subscriber aborts the rest of that notification
 *  pass and the already-applied state cannot be un-applied — `safeSet` only keeps
 *  the throw from reaching our caller. Our own transitions are single-set where
 *  possible and every entry dereference below is individually guarded, so our
 *  actions and our own reset subscriber never throw. */
const safeSet = (fn: () => void): void => {
  try { fn(); } catch { /* state was already applied before notification */ }
};

/** `Array.isArray` that degrades to false on a revoked proxy / hostile
 *  value instead of throwing into a zustand updater (where the throw
 *  would abort the publish and strand the holders the updater fills). */
const safeIsArray = (value: unknown): boolean => {
  try { return Array.isArray(value); } catch { return false; }
};

/** Entry + id read ONCE into a local snapshot: an entry whose `id` getter
 *  returns a different value per read must be decided by the single value
 *  captured here (`safeEntry` + a second `safeEntryId` would read it twice
 *  and could pair one entry with another entry's id). */
const safeEntryWithId = <T extends object>(entry: unknown): { entry: T; id: number } | null => {
  try {
    if (!entry || typeof entry !== 'object') return null;
    const id = (entry as { id?: unknown }).id;
    return typeof id === 'number' && Number.isFinite(id) ? { entry: entry as T, id } : null;
  } catch { return null; }
};

/** A shallow copy of an unknown list, with the ITERATION ITSELF inside the
 *  try: `for...of` steps the iterator BETWEEN entries, outside any per-entry
 *  guard, so a queue whose iterator throws mid-step would otherwise abort the
 *  whole `ask`/`answer`/subscription pass. The yielded PREFIX is preserved
 *  (never discarded to an empty snapshot — that dropped real queued entries
 *  from every publish computed off the snapshot, and with an equally partial
 *  `prev` snapshot in the reset subscription their asks hung forever) and the
 *  throw is flagged `incomplete`, so confirm-queue callers can orphan-settle
 *  any previously-known token absent from the partial prefix. A value that
 *  is not an array or iterable at all reads as an empty COMPLETE snapshot
 *  (an external partial reset dropped the list); entries in a well-behaved
 *  list are unaffected (per-entry throwing getters are still isolated by the
 *  `safeEntryWithId`/`safeToastWithId` guards). */
/** Hard iteration bound for list snapshots: a real confirm queue/toast list
 *  is nowhere near this size, but a foreign-seeded INFINITE iterable (a
 *  generator that never ends) would otherwise hang every snapshot — including
 *  the reset subscription, freezing `ask`/`answer` forever. Snapshots are
 *  capped at this many entries; an iterable that exceeds the cap is treated
 *  as a READ FAILURE (an empty INCOMPLETE snapshot, skipped by callers'
 *  incomplete-snapshot handling) instead of being consumed without bound. */
const MAX_ARRAY_SNAPSHOT_ITEMS = 10_000;

const safeArraySnapshotDetailed = (value: unknown): { items: unknown[]; incomplete: boolean } => {
  const out: unknown[] = [];
  try {
    if (!value || (typeof value !== 'object' && typeof value !== 'function' && typeof value !== 'string')) {
      return { items: out, incomplete: false };
    }
    let iteratorFn: unknown;
    try {
      iteratorFn = (value as Iterable<unknown>)[Symbol.iterator];
    } catch { return { items: out, incomplete: true }; }
    if (typeof iteratorFn !== 'function') {
      // A non-iterable reads empty-complete — unless it IS an array (a list
      // whose iterator was replaced by a non-function): that list's entries
      // are unreachable exactly as if iteration had thrown at the first step.
      let isArray = false;
      try { isArray = Array.isArray(value); } catch { return { items: out, incomplete: true }; }
      return { items: out, incomplete: isArray };
    }
    // Guarded iterator close for the cap/error exits below: `return?.()`
    // is invoked (once) before any early incomplete return once an
    // iterator exists, so a generator's `finally` runs instead of being
    // abandoned suspended. The close itself (the `return` read, the call,
    // a rejecting returned thenable) can never escape or mask the exit.
    let closeIterator: (() => void) | null = null;
    try {
      // Obtain the iterator by calling the CAPTURED `Symbol.iterator`
      // function with the value as receiver, then step it manually: a
      // `for...of` would RE-READ `value[Symbol.iterator]` (a second,
      // possibly different or throwing getter read) instead of using the
      // function captured above.
      let iterator: unknown;
      try {
        iterator = (iteratorFn as (this: unknown) => Iterator<unknown>).call(value);
      } catch { return { items: out, incomplete: true }; }
      if (!iterator || (typeof iterator !== 'object' && typeof iterator !== 'function')) {
        return { items: out, incomplete: true };
      }
      const iteratorObject = iterator as Iterator<unknown>;
      let iteratorClosed = false;
      closeIterator = () => {
        if (iteratorClosed) return;
        iteratorClosed = true;
        try {
          const returnFn: unknown = iteratorObject.return;
          if (typeof returnFn === 'function') {
            void Promise.resolve((returnFn as (this: Iterator<unknown>) => unknown).call(iteratorObject)).catch(() => {});
          }
        } catch { /* a throwing close never masks the snapshot exit */ }
      };
      let nextFn: unknown;
      try { nextFn = iteratorObject.next; } catch { closeIterator(); return { items: out, incomplete: true }; }
      if (typeof nextFn !== 'function') { closeIterator(); return { items: out, incomplete: true }; }
      const nextTyped = nextFn as (this: Iterator<unknown>) => IteratorResult<unknown, unknown>;
      for (;;) {
        let step: IteratorResult<unknown, unknown>;
        try { step = nextTyped.call(iteratorObject); } catch { closeIterator(); return { items: out, incomplete: true }; }
        // Step valid if object OR function (a callable result object is a
        // legitimate iterator result); only nullish/primitive steps fail.
        if (!step || (typeof step !== 'object' && typeof step !== 'function')) { closeIterator(); return { items: out, incomplete: true }; }
        let done: unknown;
        let stepValue: unknown;
        try {
          done = step.done;
          if (!done) stepValue = step.value;
        } catch { closeIterator(); return { items: out, incomplete: true }; }
        if (done) break;
        out.push(stepValue);
        if (out.length > MAX_ARRAY_SNAPSHOT_ITEMS) {
          // Cap exceeded: stop consuming (never hang on an infinite
          // iterable) and treat the read as failed — skip this snapshot
          // entirely rather than publishing a truncated prefix as if it
          // were the queue. `incomplete` lets confirm callers orphan-settle
          // the known asks this unreadable queue drops, so none hang.
          closeIterator();
          return { items: [], incomplete: true };
        }
      }
    } catch {
      try { closeIterator?.(); } catch { /* the close is already guarded */ }
      return { items: out, incomplete: true };
    }
    return { items: out, incomplete: false };
  } catch { return { items: out, incomplete: true }; }
};

const safeArraySnapshot = (value: unknown): unknown[] => safeArraySnapshotDetailed(value).items;

/** The settlement token for a published entry: identity (WeakMap) first, then
 *  the id registration for clones whose identity was lost. */
const tokenForConfirmEntry = (entry: object, id: number): object | undefined => {
  try {
    return tokenByConfirmEntry.get(entry) ?? tokenByConfirmId.get(id);
  } catch { return undefined; }
};

/** TOKEN-STRICT identity token (WeakMap only, NO bare-id fallback): used for
 *  PRESENCE checks in the reset subscription. A foreign entry seeded with
 *  the same numeric id as a real ask must not count as that ask still being
 *  present — with the id fallback it inherited the real token, the dropped
 *  ask never orphan-settled, and answering the foreign entry settled the
 *  real promise. Presence is token-identity or it is not presence. */
const tokenForConfirmEntryStrict = (entry: object): object | undefined => {
  try {
    return tokenByConfirmEntry.get(entry);
  } catch { return undefined; }
};

const isConfirmTokenSettled = (token: object | undefined): boolean =>
  token !== undefined && settledConfirmTokens.has(token);

/** Tokens are recorded settled BEFORE any publication; the raw resolver is
 *  removed from the token map first, then invoked guarded. Never touches
 *  `entry.resolve`. A token with no registered resolver (foreign/fake entry)
 *  records NOTHING — recording it is what poisoned a future ask at that id. */
const settleConfirmByToken = (token: object | undefined, ok: boolean): boolean => {
  if (!token || settledConfirmTokens.has(token)) return false;
  const raw = rawResolversByToken.get(token);
  if (!raw) return false;
  settledConfirmTokens.add(token);
  rawResolversByToken.delete(token);
  knownUnsettledConfirmTokens.delete(token);
  try { raw(ok); } catch { /* the raw promise resolver cannot throw in practice */ }
  return true;
};

/** Id-keyed settle for orphan paths whose entry object may be a clone: resolves
 *  the CURRENTLY registered token for the id, then settles by token. */
const settleConfirmById = (id: number | null, ok: boolean): boolean => {
  if (id === null) return false;
  return settleConfirmByToken(tokenByConfirmId.get(id), ok);
};

/** Record a token as known-unsettled (see `knownUnsettledConfirmTokens`): only
 *  tokens with a live raw resolver count — a foreign entry borrowing a stale
 *  id registration must not resurrect a settled/dead token into the set. */
const noteKnownConfirmToken = (token: object | undefined, id: number): void => {
  if (token && rawResolversByToken.has(token)) knownUnsettledConfirmTokens.set(token, id);
};

/** Non-array toasts (external partial reset) read as an empty list. */
const safeToastsOf = (state: FeedbackState): Toast[] => {
  try {
    // Read `state.toasts` ONCE into a local: a per-read-varying getter
    // must not pair the `Array.isArray` verdict from one read with a
    // different value from a second read.
    const local: unknown = state.toasts;
    return Array.isArray(local) ? local as Toast[] : [];
  } catch { return []; }
};

/** A toast entry that survives filtering, with every field read ONCE:
 *  non-null object whose id is finite AND whose UI-required fields have
 *  their render types (mirroring `snapshotToast` in Feedback.tsx: string
 *  `message`, `tone` in {'info','success','error'}, `undo` absent or a
 *  function). A malformed (non-throwing) entry is skipped entirely — mere
 *  readability is not enough, or it would occupy an eviction slot for a
 *  toast the UI discards. Callers compare the snapshotted id, never re-read. */
const safeToastWithId = (entry: unknown): { toast: Toast; id: number } | null => {
  let toast: Toast;
  let id: number;
  try {
    if (!entry || typeof entry !== 'object') return null;
    toast = entry as Toast;
    const readId = toast.id;
    if (typeof readId !== 'number' || !Number.isFinite(readId)) return null;
    id = readId;
    const message = toast.message;
    if (typeof message !== 'string') return null;
    const tone = toast.tone;
    if (tone !== 'info' && tone !== 'success' && tone !== 'error') return null;
  } catch { return null; }
  // Undo read in its OWN guarded pass: a throwing `undo` getter degrades
  // to a plain toast (valid, undo read as undefined here) instead of
  // discarding the whole entry as malformed. A readable malformed undo
  // (present but not a function) still rejects the entry.
  try {
    const undo = toast.undo;
    if (undo !== undefined && typeof undo !== 'function') return null;
  } catch { /* throwing undo: plain toast, still valid */ }
  return { toast, id };
};
/** A toast entry snapshotted with its id preserved in ONE pass (mirroring
 *  `safeConfirmSnapshot`): the id is read in its own guarded pass and kept
 *  even when a LATER field getter throws or is malformed (`shapeValid`
 *  false), so callers that snapshot the occupied-id set AND the kept entry
 *  from the same object never read `id` twice. A per-read-varying `id`
 *  getter must not pair the occupied set's first read with the kept
 *  entry's second read (which could equal `nextId` and allocate a
 *  colliding duplicate that `dismiss` then removes both of). */
const safeToastSnapshot = (entry: unknown): { toast: Toast; id: number; shapeValid: boolean; undo: boolean } | null => {
  let candidate: Toast;
  let id: number;
  try {
    if (!entry || typeof entry !== 'object') return null;
    candidate = entry as Toast;
    const readId = candidate.id;
    if (typeof readId !== 'number' || !Number.isFinite(readId)) return null;
    id = readId;
  } catch { return null; }
  let shapeValid = true;
  // The undo flag from THIS read, carried alongside the snapshot so push's
  // eviction scan never re-reads `undo` (a per-read-varying getter would
  // otherwise evict an Undo toast as plain — or retain a plain one — based
  // on a second read that disagrees with the snapshot's).
  let hasUndo = false;
  try {
    const message = candidate.message;
    if (typeof message !== 'string') shapeValid = false;
    const tone = candidate.tone;
    if (tone !== 'info' && tone !== 'success' && tone !== 'error') shapeValid = false;
  } catch { shapeValid = false; }
  // Undo read in its OWN guarded pass: a throwing `undo` getter degrades
  // to a plain toast (shape stays valid, undo flag false) instead of
  // invalidating the whole snapshot. A readable malformed undo (present
  // but not a function) still invalidates the shape.
  try {
    const undo = candidate.undo;
    if (undo !== undefined && typeof undo !== 'function') shapeValid = false;
    hasUndo = typeof undo === 'function';
  } catch { hasUndo = false; }
  return { toast: candidate, id, shapeValid, undo: hasUndo };
};

/** Identity set of every toast entry object the reset subscription below has
 *  observed IN a published `toasts` list. `push`'s landed-verify consults it
 *  to tell landed-then-gone from never-landed: an entry present in the
 *  published snapshot a subscriber received, but synchronously dismissed /
 *  evicted by a later subscriber in that same notification, is ABSENT from
 *  the post-set state yet genuinely landed (return its id — retrying would
 *  publish up to 10 duplicate toasts); an attempt whose merge threw before
 *  any notification is never in this set (retry, never a phantom id).
 *  Identity, never bare id: a foreign entry seeded with the same id cannot
 *  lend its presence to this attempt's entry object. A WeakSet keyed by the
 *  entry objects themselves, so membership dies with the entry. No entry
 *  FIELDS are read here (array membership only), so per-read-varying getters
 *  on entries see no extra reads from this scan. */
const seenToastEntries = new WeakSet<object>();
const noteSeenToastEntries = (state: FeedbackState, prev?: FeedbackState): void => {
  try {
    // Unchanged `toasts` reference: this exact list was already scanned when
    // it published, so confirm-only notifications cost no toasts reads.
    if (prev) {
      let unchanged = false;
      try { unchanged = state.toasts === prev.toasts; } catch { unchanged = false; }
      if (unchanged) return;
    }
    for (const candidate of safeArraySnapshot(safeToastsOf(state))) {
      try {
        if (candidate && typeof candidate === 'object') seenToastEntries.add(candidate);
      } catch { /* per-entry isolation: one hostile entry must not abort the scan */ }
    }
  } catch { /* a hostile toasts list must not abort the subscription pass */ }
};

/** A confirm entry snapshotted in ONE pass: id/title/message/confirmLabel are
 *  each read exactly once here, so the returned id and `shapeValid` always
 *  describe the same read (a per-read-varying getter can never pair one
 *  entry's id with another read's fields). `shapeValid` covers every field
 *  the UI dereferences when rendering (`title`, `confirmLabel`, `message` —
 *  mirroring `snapshotConfirm` in Feedback.tsx): a foreign entry seeded with
 *  a finite id but a missing/non-string confirmLabel (or title/message) is
 *  NOT a real prompt — `publishAskConfirm`/promotion skip/evict it instead
 *  of queueing behind a prompt that can never render meaningfully. */
const safeConfirmSnapshot = (entry: unknown): { entry: ConfirmRequest; id: number; shapeValid: boolean } | null => {
  // The id is read in its OWN guarded pass and preserved even when a LATER
  // field getter throws: discarding the whole snapshot then (and re-reading
  // the id in a fallback) could skip a real entry whose re-read throws or
  // changes, hanging its promise. A later-field throw instead yields the
  // preserved id with `shapeValid: false` (presence/orphan settling by that
  // id/token keeps working; shape-gated promotion still drops it).
  let candidate: ConfirmRequest;
  let id: number;
  try {
    if (!entry || typeof entry !== 'object') return null;
    candidate = entry as ConfirmRequest;
    const readId = candidate.id;
    if (typeof readId !== 'number' || !Number.isFinite(readId)) return null;
    id = readId;
  } catch { return null; }
  let shapeValid = true;
  try {
    const title = candidate.title;
    if (typeof title !== 'string') shapeValid = false;
    const confirmLabel = candidate.confirmLabel;
    if (typeof confirmLabel !== 'string') shapeValid = false;
    const message = candidate.message;
    if (message !== undefined && typeof message !== 'string') shapeValid = false;
  } catch { shapeValid = false; }
  return { entry: candidate, id, shapeValid };
};

/** Snapshots of a queue's entries: each entry's id read once (via the
 *  single-pass confirm snapshot, which also reports shape validity), paired
 *  with its settlement token. The list itself is copied by guarded index (see
 *  `safeArraySnapshot`) so a throwing iterator cannot abort the caller.
 *  Entries whose later field getters throw still snapshot by the id that
 *  snapshot successfully read (shapeValid false) so presence/orphan settling
 *  keeps working for them — the id is NEVER re-read in a fallback, which
 *  could pair the entry with a different (or throwing) second read. */
type ConfirmQueueSnapshots = Array<{ entry: ConfirmRequest; id: number; token: object | undefined; shapeValid: boolean }>;
const queueSnapshotsDetailed = (queue: unknown, strictToken = false): { snaps: ConfirmQueueSnapshots; incomplete: boolean } => {
  const { items, incomplete } = safeArraySnapshotDetailed(queue);
  const out: ConfirmQueueSnapshots = [];
  for (const candidate of items) {
    const snap = safeConfirmSnapshot(candidate);
    if (!snap) continue;
    const token = strictToken ? tokenForConfirmEntryStrict(snap.entry) : tokenForConfirmEntry(snap.entry, snap.id);
    noteKnownConfirmToken(token, snap.id);
    out.push({ entry: snap.entry, id: snap.id, token, shapeValid: snap.shapeValid });
  }
  return { snaps: out, incomplete };
};

const queueSnapshotsOf = (queue: unknown, strictToken = false): ConfirmQueueSnapshots =>
  queueSnapshotsDetailed(queue, strictToken).snaps;

/** Live (non-null, unsettled, readable-id, shape-valid) queue entries;
 *  everything else — settled, id-less, or malformed (missing/non-string
 *  confirmLabel/title/message) — is dropped, so a malformed queued confirm
 *  can never be promoted into a phantom prompt that blocks the queue. */
const liveQueueOf = (queue: unknown): ConfirmRequest[] =>
  queueSnapshotsOf(queue)
    .filter((snap) => snap.shapeValid && !isConfirmTokenSettled(snap.token))
    .map((snap) => snap.entry);

const safeQueueOf = (state: FeedbackState): unknown => {
  try { return state.confirmQueue; } catch { return []; }
};

const safeGetState = (): FeedbackState | null => {
  try { return useFeedback.getState(); } catch { return null; }
};

/** Strict (WeakMap-identity) tokens AND readable ids of the entries a state
 *  snapshot actually keeps visible/queued: the presence sets for orphan
 *  settling. A token is noted known as a side effect of snapshotting its
 *  entry. Both sets come from the SAME single-read snapshots (ids collected
 *  alongside the tokens), so a per-read-varying `id` getter can never pair a
 *  token from one read with an id from another. */
const presentConfirmInfoOfState = (state: FeedbackState): { tokens: Set<object>; ids: Set<number> } => {
  const tokens = new Set<object>();
  const ids = new Set<number>();
  try {
    const visible = (() => { try { return safeEntryWithId<ConfirmRequest>(state.confirm); } catch { return null; } })();
    if (visible) {
      ids.add(visible.id);
      const token = tokenForConfirmEntryStrict(visible.entry);
      if (token) { tokens.add(token); noteKnownConfirmToken(token, visible.id); }
    }
  } catch { /* presence reads never abort the caller */ }
  try {
    for (const snap of queueSnapshotsDetailed(safeQueueOf(state), true).snaps) {
      ids.add(snap.id);
      if (snap.token) tokens.add(snap.token);
    }
  } catch { /* presence reads never abort the caller */ }
  return { tokens, ids };
};

/** Presence in the CURRENT state, recomputed from a fresh read and only
 *  trusted when the confirm-state version stayed put across the read: entry
 *  getters can reentrantly `ask()`/seed during the snapshot reads (bumping
 *  the version via the reset subscription), and a presence set computed
 *  before such a seed must not be used to orphan-settle the seeded ask —
 *  retry from the then-current state instead. Returns null when presence is
 *  UNKNOWN (a throwing `getState()`, or the version kept moving through
 *  every attempt): unknown is not absent, so callers settle nothing. */
const freshPresentConfirmInfoOfCurrentState = (): { tokens: Set<object>; ids: Set<number> } | null => {
  for (let attempt = 0; attempt < 10; attempt += 1) {
    const versionAtRead = confirmStateVersion;
    const fresh = safeGetState();
    if (!fresh) return null;
    const info = presentConfirmInfoOfState(fresh);
    if (confirmStateVersion !== versionAtRead) continue;
    return info;
  }
  return null;
};

/** Post-publish orphan settle against the CURRENT state: settle every token
 *  known at entry that is absent from the then-current visible/queued set —
 *  rechecked per token against a fresh read, so a reentrant ask that landed
 *  while earlier reads ran (registered after the entry snapshot) is never
 *  settled by this older publish, and a pinned in-flight publish is skipped. */
const settleKnownConfirmTokensAbsentFromCurrentState = (exclude?: ReadonlySet<object>): void => {
  const knownAtEntry = [...knownUnsettledConfirmTokens.keys()];
  if (knownAtEntry.length === 0) return;
  for (const token of knownAtEntry) {
    try {
      if (exclude?.has(token) || pinnedConfirmTokens.has(token)) continue;
      if (!knownUnsettledConfirmTokens.has(token)) continue;
      // Version-checked presence (like the subscription's fresh recheck):
      // a non-version-checked snapshot can miss a getter re-seed that
      // landed DURING the presence reads (the re-seeded ask is present in
      // the then-current state but absent from the stale snapshot), falsely
      // resolving a present confirm `false`. `freshPresent…` retries from
      // the then-current state whenever `confirmStateVersion` moved during
      // the snapshot, and returns null when presence is UNKNOWN (throwing
      // `getState()`, or the version kept moving): unknown is not absent,
      // so settle nothing for this token — it stays known for a later,
      // readable pass to settle.
      const freshInfo = freshPresentConfirmInfoOfCurrentState();
      if (!freshInfo) continue;
      if (freshInfo.tokens.has(token)) continue;
      if (!settleConfirmByToken(token, false)) knownUnsettledConfirmTokens.delete(token);
    } catch { /* per-token isolation: keep settling the rest */ }
  }
};

/** Settle ONLY the collected candidate tokens (a publish's incomplete-snapshot
 *  suffix, gathered INSIDE the updater) — and only AFTER the publish verified
 *  applied. Presence is rechecked per token against a fresh, version-stable
 *  read (like the mop-up above): a token a reentrant publish re-seeded during
 *  the merge/notification is present and never settled by this older publish,
 *  and unknown presence settles nothing. Pinned in-flight publishes are
 *  skipped (their own publish path settles them). */
const settleCollectedConfirmTokensAbsentFromCurrentState = (
  tokens: Iterable<object>,
  exclude?: ReadonlySet<object>,
): void => {
  const seen = new Set<object>();
  for (const token of tokens) {
    try {
      if (seen.has(token)) continue;
      seen.add(token);
      if (exclude?.has(token) || pinnedConfirmTokens.has(token)) continue;
      if (!knownUnsettledConfirmTokens.has(token)) continue;
      const freshInfo = freshPresentConfirmInfoOfCurrentState();
      if (!freshInfo) continue;
      if (freshInfo.tokens.has(token)) continue;
      if (!settleConfirmByToken(token, false)) knownUnsettledConfirmTokens.delete(token);
    } catch { /* per-token isolation: keep settling the rest */ }
  }
};

/** The store's ORIGINAL actions, captured at creation (populated right after
 *  `create` below, before any caller can run). `dismiss`'s replace-mode
 *  force fallback installs a fresh state object field-by-field; a field read
 *  that throws (or a foreign reset that dropped the action) must fall back
 *  to these captured functions rather than installing `undefined` verbatim
 *  and breaking the store's action surface. */
const originalFeedbackActions: {
  push: FeedbackState['push'] | null;
  dismiss: FeedbackState['dismiss'] | null;
  ask: FeedbackState['ask'] | null;
  answer: FeedbackState['answer'] | null;
} = { push: null, dismiss: null, ask: null, answer: null };

export const useFeedback = create<FeedbackState>((set, get) => {
  /** Settle a published confirm by its token AND remove/promote its entry.
   *  This is the function behind a published entry's `resolve` (and behind
   *  `answer`): resolving the raw promise alone would leave the entry visible
   *  or queued as a phantom nobody can answer. The queue is recomputed from
   *  the CURRENT state inside the publishing functional `set`, and a version
   *  check around the snapshot compute (plus a still-present verify after the
   *  publish) recomputes if a reentrant change landed mid-computation instead
   *  of publishing a stale queue over it. Settling via the token map happens
   *  BEFORE the publish, so a throwing subscriber cannot hang the caller. */
  const settlePublishedConfirm = (
    token: object | undefined,
    id: number,
    ok: boolean,
    // `answer()`-only strict mode: `token` is already the WeakMap-identity
    // token (or undefined for a foreign entry). The bare-id fallback must
    // NEVER be consulted here — a foreign seeded entry squatting on a QUEUED
    // ask's id would otherwise borrow that ask's tokenByConfirmId registration
    // and answering it would settle (and discard) the still-queued real ask.
    // In strict mode a token-less entry matches ONLY by exact object identity
    // (the captured foreign entry), so it is evicted/promoted past without
    // settling anything; a token-carrying entry matches by that token only.
    // All other callers (a published entry's own `resolve`) keep the legacy
    // token-less id branch below.
    strictInfo?: { foreignEntry: object },
  ): void => {
    try {
      // Strictly identity/token-based matching: when the caller carries a
      // token (every real ask's resolver does), an entry matches ONLY when
      // its snapshotted token is that very token — a replayed/superseded
      // resolve must never remove/promote a foreign entry that merely
      // squats on the same numeric id (its snapToken is undefined or a
      // different ask's token). The token-less branch exists solely for
      // answering foreign seeded entries (the UI eviction path), where the
      // id is the only identity available and no promise is registered.
      const matches = (snapId: number, snapToken: object | undefined, snapEntry?: object): boolean => {
        if (strictInfo) {
          return token !== undefined
            ? (snapId === id && snapToken === token)
            : snapEntry === strictInfo.foreignEntry;
        }
        return token === undefined ? snapId === id : (snapId === id && snapToken === token);
      };
      for (let attempt = 0; attempt < 10; attempt += 1) {
        const versionAtCompute = confirmStateVersion;
        const state = get();
        const visibleSnap = (() => { try { return safeEntryWithId<ConfirmRequest>(state.confirm); } catch { return null; } })();
        void queueSnapshotsOf(safeQueueOf(state));
        if (confirmStateVersion !== versionAtCompute) continue;
        // Derive a token only from the visible entry THIS call targets
        // (same snapshotted id): a token borrowed from a different visible
        // entry would settle the wrong ask out of order. In `answer()` strict
        // mode the token is used EXACTLY as passed (WeakMap identity or
        // undefined): no `tokenForConfirmEntry` re-derivation and no
        // `settleConfirmById` fallback — either would let a foreign entry
        // borrow the token of a queued ask sharing its id and settle it.
        if (strictInfo) {
          if (token !== undefined) settleConfirmByToken(token, ok);
        } else {
          const effectiveToken = token
            ?? (visibleSnap && visibleSnap.id === id ? tokenForConfirmEntry(visibleSnap.entry, visibleSnap.id) : undefined);
          if (!settleConfirmByToken(effectiveToken, ok) && effectiveToken === undefined) settleConfirmById(id, ok);
        }
        // Suffix tokens dropped by an incomplete snapshot are only
        // COLLECTED inside the updater (below): zustand merges the
        // updater's partial AFTER it returns, so settling them inside
        // would resolve asks `false` even when that merge throws and the
        // queue is never replaced (phantoms kept, promises already
        // settled). They settle post-publish, only once the removal
        // verified landed (the post-set check below).
        const suffixTokensHolder: { tokens: object[] } = { tokens: [] };
        safeSet(() => set((latest) => {
          // Version recheck INSIDE the updater (the pre-set check above only
          // covers the probe reads): a nested ask()/seed during the snapshot
          // reads below bumps `confirmStateVersion` (via the reset
          // subscription); publishing the queue/promotion computed from the
          // pre-nested snapshot would overwrite the nested entry with a
          // stale queue. Abort this attempt (`{}`) and let the outer loop
          // recompute from the then-current state, nested entry included.
          const versionAtUpdater = confirmStateVersion;
          // ONE full snapshot pass for the visible entry: its id and shape
          // validity describe the same read, so the queued-branch promotion
          // below consumes THIS capture instead of re-reading `id` through a
          // second `safeConfirmSnapshot` (a per-read-varying `id` getter
          // could otherwise pair one read's id with another read's shape).
          const latestVisible = (() => { try { return safeConfirmSnapshot(latest.confirm); } catch { return null; } })();
          const latestVisibleToken = latestVisible
            ? (strictInfo
              ? tokenForConfirmEntryStrict(latestVisible.entry)
              : tokenForConfirmEntry(latestVisible.entry, latestVisible.id)) : undefined;
          if (latestVisible && matches(latestVisible.id, latestVisibleToken, latestVisible.entry)) {
            const detailed = queueSnapshotsDetailed(safeQueueOf(latest));
            const live = detailed.snaps
              .filter((snap) => snap.shapeValid && !isConfirmTokenSettled(snap.token))
              .map((snap) => snap.entry);
            if (confirmStateVersion !== versionAtUpdater) return {};
            if (detailed.incomplete) {
              // This publish drops every suffix token the partial snapshot
              // never yielded: COLLECT them for the publish that removed
              // them (settled post-verify below, never inside the updater
              // — a merge throw must leave them unsettled for the retry).
              const presentTokens = new Set<object>();
              for (const entry of live) {
                const t = tokenForConfirmEntryStrict(entry);
                if (t) presentTokens.add(t);
              }
              suffixTokensHolder.tokens = [...knownUnsettledConfirmTokens.keys()]
                .filter((candidate) => !presentTokens.has(candidate));
            }
            return { confirm: live[0] ?? null, confirmQueue: live.slice(1) };
          }
          const detailed = queueSnapshotsDetailed(safeQueueOf(latest), !!strictInfo);
          const snaps = detailed.snaps;
          if (confirmStateVersion !== versionAtUpdater) return {};
          if (!snaps.some((snap) => matches(snap.id, snap.token, snap.entry))) return {};
          const remainingEntries = snaps.filter((snap) => !matches(snap.id, snap.token, snap.entry)).map((snap) => snap.entry);
          if (detailed.incomplete) {
            const presentTokens = new Set<object>();
            if (latestVisible && !matches(latestVisible.id, latestVisibleToken, latestVisible.entry)) {
              const t = tokenForConfirmEntryStrict(latestVisible.entry);
              if (t) presentTokens.add(t);
            }
            for (const entry of remainingEntries) {
              const t = tokenForConfirmEntryStrict(entry);
              if (t) presentTokens.add(t);
            }
            // Collected, not settled: see the visible-branch note above.
            suffixTokensHolder.tokens = [...knownUnsettledConfirmTokens.keys()]
              .filter((candidate) => !presentTokens.has(candidate));
          }
          // Queued-branch promotion: when the visible slot holds no live
          // prompt (empty, shape-invalid, or a settled phantom), removing
          // this queued entry must promote the next live queued question
          // into the slot instead of leaving it stranded behind the
          // empty/invalid occupant. A live visible prompt is kept.
          const visibleFullSnap = latestVisible;
          if (confirmStateVersion !== versionAtUpdater) return {};
          const visibleOccupied = !!visibleFullSnap?.shapeValid && !isConfirmTokenSettled(latestVisibleToken);
          if (!visibleOccupied) {
            const headSnap = snaps.find((snap) => !matches(snap.id, snap.token, snap.entry)
              && snap.shapeValid && !isConfirmTokenSettled(snap.token));
            if (headSnap) {
              return {
                confirm: headSnap.entry,
                confirmQueue: snaps
                  .filter((snap) => !matches(snap.id, snap.token, snap.entry) && snap !== headSnap)
                  .map((snap) => snap.entry),
              };
            }
          }
          return { confirmQueue: remainingEntries };
        }));
        const after = get();
        const afterVisible = (() => { try { return safeEntryWithId<ConfirmRequest>(after.confirm); } catch { return null; } })();
        const afterVisibleToken = afterVisible
          ? (strictInfo
            ? tokenForConfirmEntryStrict(afterVisible.entry)
            : tokenForConfirmEntry(afterVisible.entry, afterVisible.id)) : undefined;
        const stillVisible = !!afterVisible && matches(afterVisible.id, afterVisibleToken, afterVisible.entry);
        const stillQueued = queueSnapshotsOf(safeQueueOf(after), !!strictInfo).some((snap) => matches(snap.id, snap.token, snap.entry));
        if (!stillVisible && !stillQueued) {
          // The removal verified landed (post-set check): now — and only
          // now — settle the collected suffix tokens, then any other
          // known token this publish dropped from the queue without an
          // answer (malformed entry filtered out) via the fresh mop-up.
          settleCollectedConfirmTokensAbsentFromCurrentState(suffixTokensHolder.tokens);
          settleKnownConfirmTokensAbsentFromCurrentState();
          return;
        }
      }
      // Retry exhaustion: the version kept moving under every attempt, so
      // the guarded publish never landed — but the token must not hang and
      // the phantom entry must not block the queue forever. Force-settle
      // (mirroring `publishAskConfirm`'s exhaustion path): settle the token
      // with the caller's outcome first (no entry reads needed), then remove
      // the matching entry UNCONDITIONALLY (no version recheck), promoting
      // the live queue head when the visible entry was the match.
      try {
        const exhaustedState = get();
        const exhaustedVisible = (() => { try { return safeEntryWithId<ConfirmRequest>(exhaustedState.confirm); } catch { return null; } })();
        const exhaustedToken = token
          ?? (!strictInfo && exhaustedVisible && exhaustedVisible.id === id
            ? tokenForConfirmEntry(exhaustedVisible.entry, exhaustedVisible.id) : undefined);
        if (exhaustedToken && !isConfirmTokenSettled(exhaustedToken)) {
          settleConfirmByToken(exhaustedToken, ok);
        }
        const matchedEntryHolder: { entry: object | null } = { entry: null };
        safeSet(() => set((latest) => {
          const latestVisible = (() => { try { return safeEntryWithId<ConfirmRequest>(latest.confirm); } catch { return null; } })();
          const latestVisibleToken = latestVisible
            ? (strictInfo
              ? tokenForConfirmEntryStrict(latestVisible.entry)
              : tokenForConfirmEntry(latestVisible.entry, latestVisible.id)) : undefined;
          if (latestVisible && matches(latestVisible.id, latestVisibleToken, latestVisible.entry)) {
            matchedEntryHolder.entry = latestVisible.entry;
            const live = liveQueueOf(safeQueueOf(latest));
            return { confirm: live[0] ?? null, confirmQueue: live.slice(1) };
          }
          const snaps = queueSnapshotsOf(safeQueueOf(latest), !!strictInfo);
          const matchedSnap = snaps.find((snap) => matches(snap.id, snap.token, snap.entry));
          if (!matchedSnap) return {};
          matchedEntryHolder.entry = matchedSnap.entry;
          return { confirmQueue: snaps.filter((snap) => !matches(snap.id, snap.token, snap.entry)).map((snap) => snap.entry) };
        }));
        // Replace-mode fallback (mirroring `dismiss`): every merge above
        // can throw before applying when the live state carries a throwing
        // enumerable getter — `safeSet` swallows it with the phantom entry
        // still in place. When the matched entry is STILL present after
        // the forced merge, install a fresh state directly (replace mode
        // never copies the poisoned state), built field-by-field from
        // individually read known keys with the original actions as the
        // fallback for unreadable/non-function action fields.
        {
          const stillPresentAfterMerge = ((): boolean => {
            const fresh = safeGetState();
            if (!fresh) return false;
            const freshVisible = (() => { try { return safeEntryWithId<ConfirmRequest>(fresh.confirm); } catch { return null; } })();
            const freshVisibleToken = freshVisible
              ? (strictInfo
                ? tokenForConfirmEntryStrict(freshVisible.entry)
                : tokenForConfirmEntry(freshVisible.entry, freshVisible.id)) : undefined;
            if (freshVisible && matches(freshVisible.id, freshVisibleToken, freshVisible.entry)) return true;
            return queueSnapshotsOf(safeQueueOf(fresh), !!strictInfo)
              .some((snap) => matches(snap.id, snap.token, snap.entry));
          })();
          if (stillPresentAfterMerge) {
            safeSet(() => set((latest) => {
              const field = (key: keyof FeedbackState): unknown => {
                try { return latest[key]; } catch { return undefined; }
              };
              const actionField = (key: 'push' | 'dismiss' | 'ask' | 'answer'): unknown => {
                const value = field(key);
                return typeof value === 'function' ? value : originalFeedbackActions[key];
              };
              const toastsField = field('toasts');
              // Snapshot ONCE and spread that already-taken snapshot array:
              // re-snapshotting (or spreading the live field) would re-read
              // the iterator and could pair one read's verdict with another
              // read's entries.
              const toastsSnapshot = safeArraySnapshotDetailed(toastsField);
              let toasts: Toast[] = [];
              if (safeIsArray(toastsField)) {
                toasts = toastsSnapshot.incomplete ? toastsField as Toast[] : [...toastsSnapshot.items] as Toast[];
              } else if (toastsSnapshot.incomplete) {
                toasts = toastsField as Toast[];
              }
              const confirmField = field('confirm');
              const queueField = field('confirmQueue');
              const visibleSnap = (() => { try { return safeEntryWithId<ConfirmRequest>(confirmField); } catch { return null; } })();
              const visibleToken = visibleSnap
                ? (strictInfo
                  ? tokenForConfirmEntryStrict(visibleSnap.entry)
                  : tokenForConfirmEntry(visibleSnap.entry, visibleSnap.id)) : undefined;
              let nextConfirm: unknown = confirmField ?? null;
              let nextQueue: unknown = queueField ?? [];
              if (visibleSnap && matches(visibleSnap.id, visibleToken, visibleSnap.entry)) {
                matchedEntryHolder.entry = visibleSnap.entry;
                const live = liveQueueOf(queueField);
                nextConfirm = live[0] ?? null;
                nextQueue = live.slice(1);
              } else {
                const snaps = queueSnapshotsOf(queueField, !!strictInfo);
                const matchedSnap = snaps.find((snap) => matches(snap.id, snap.token, snap.entry));
                if (matchedSnap) {
                  matchedEntryHolder.entry = matchedSnap.entry;
                  nextQueue = snaps.filter((snap) => !matches(snap.id, snap.token, snap.entry)).map((snap) => snap.entry);
                }
              }
              return {
                toasts,
                confirm: nextConfirm,
                confirmQueue: nextQueue,
                push: actionField('push'),
                dismiss: actionField('dismiss'),
                ask: actionField('ask'),
                answer: actionField('answer'),
              } as FeedbackState;
            }, true));
          }
        }
        // The replace fallback (and the forced merge before it) may leave
        // the visible slot empty/invalid with a non-empty queue — e.g. the
        // matched entry was QUEUED, so its removal only filtered the queue
        // and promoted nobody, while the slot held no valid prompt. Mirror
        // `dismiss`'s post-replace promotion: token-guarded publish of the
        // queue head (shape-valid, unsettled, never the just-matched entry,
        // and never on an incomplete queue snapshot) whenever the slot is
        // empty/invalid and the queue is non-empty.
        try {
          let promoted = false;
          for (let attempt = 0; attempt < 10 && !promoted; attempt += 1) {
            const versionAtCompute = confirmStateVersion;
            const freshState = safeGetState();
            if (!freshState) break;
            const visibleSnap = (() => { try { return safeConfirmSnapshot(freshState.confirm); } catch { return null; } })();
            const visibleToken = visibleSnap ? tokenForConfirmEntry(visibleSnap.entry, visibleSnap.id) : undefined;
            if (visibleSnap?.shapeValid && !isConfirmTokenSettled(visibleToken)) break;
            const detailedQueue = queueSnapshotsDetailed(safeQueueOf(freshState));
            if (confirmStateVersion !== versionAtCompute) continue;
            if (detailedQueue.incomplete) break;
            const live = detailedQueue.snaps
              .filter((snap) => snap.shapeValid && !isConfirmTokenSettled(snap.token)
                && snap.entry !== matchedEntryHolder.entry)
              .map((snap) => snap.entry);
            if (live.length === 0) break;
            const headToPromote = live[0];
            safeSet(() => set({ confirm: headToPromote, confirmQueue: live.slice(1) }));
            const afterPromotion = safeGetState();
            if (afterPromotion) {
              const visibleAfter = (() => { try { return safeEntryWithId<ConfirmRequest>(afterPromotion.confirm); } catch { return null; } })();
              if (visibleAfter && visibleAfter.entry === headToPromote) promoted = true;
              else {
                const headToken = tokenForConfirmEntryStrict(headToPromote);
                if (headToken && isConfirmTokenSettled(headToken)) promoted = true;
              }
            }
          }
        } catch { /* the promotion fallback is best-effort */ }
        if (exhaustedToken) {
          rawResolversByToken.delete(exhaustedToken);
          knownUnsettledConfirmTokens.delete(exhaustedToken);
          if (tokenByConfirmId.get(id) === exhaustedToken) tokenByConfirmId.delete(id);
          if (matchedEntryHolder.entry) {
            try { tokenByConfirmEntry.delete(matchedEntryHolder.entry); } catch { /* identity lookup only */ }
          }
        }
        // The forced removal may itself have dropped suffix tokens of an
        // incomplete queue snapshot: settle any known token it removed.
        settleKnownConfirmTokensAbsentFromCurrentState();
      } catch { /* the force fallback is best-effort; a settle never throws */ }
    } catch { /* a published resolve / answer never throws to its caller */ }
  };

  /** Publish a fresh ask computed from the CURRENT state at publish time: the
   *  decision (queue behind the visible confirm vs promote the oldest queued
   *  vs become visible) is recomputed inside the functional `set` from its
   *  latest state, with a version check around the probe compute and a
   *  still-present verify after publishing, so a reentrant change during
   *  computation is recomputed rather than overwritten by a stale queue. */
  const publishAskConfirmInner = (entry: ConfirmRequest, entryId: number, token: object): void => {
    // Duplicate/presence checks are TOKEN-IDENTITY based, never bare-id based:
    // a foreign entry that happens to carry this ask's id must not block (or
    // impersonate) this ask's publication. Identity is the entry object
    // itself or the WeakMap token registration for that object.
    const isOwnEntry = (candidate: unknown): boolean => {
      try {
        if (candidate === entry) return true;
        return !!candidate && typeof candidate === 'object'
          && tokenByConfirmEntry.get(candidate as object) === token;
      } catch { return false; }
    };
    for (let attempt = 0; attempt < 10; attempt += 1) {
      // A subscriber may have answered this ask while a previous attempt's
      // publish was notifying (settling its token): never republish a
      // settled ask as a phantom prompt.
      if (isConfirmTokenSettled(token)) {
        // Settled-exit mop-up: a subscriber may have dropped other known
        // tokens from state while settling this one — settle any absent.
        settleKnownConfirmTokensAbsentFromCurrentState();
        return;
      }
      const versionAtCompute = confirmStateVersion;
      const state = get();
      try { void safeEntryWithId<ConfirmRequest>(state.confirm); } catch { /* probe only */ }
      void queueSnapshotsOf(safeQueueOf(state));
      if (confirmStateVersion !== versionAtCompute) continue;
      if (isConfirmTokenSettled(token)) {
        settleKnownConfirmTokensAbsentFromCurrentState();
        return;
      }
      // Incomplete-suffix tokens are COLLECTED in the updater and settled
      // only after this publish verifies landed (the post-set checks
      // below): settling inside would resolve them `false` even when the
      // merge throws and the queue is never replaced.
      const suffixTokensHolder: { tokens: object[] } = { tokens: [] };
      safeSet(() => set((latest) => {
        // Version recheck INSIDE the updater: the pre-set check above only
        // covers the probe reads. A nested ask() during the snapshot reads
        // below bumps `confirmStateVersion` (via the reset subscription)
        // and publishes its own entry; returning the queue computed from
        // the pre-nested snapshot would overwrite that nested entry (and
        // orphan-settle it false). Abort (`{}`) and let the outer attempt
        // loop recompute from the then-current state, nested entry included.
        const versionAtUpdater = confirmStateVersion;
        // ONE snapshot of the visible entry: its id, fields and shape are
        // decided by the single read captured here (the previous
        // safeEntryWithId + safeConfirmShape pair read the id twice and
        // could pair one entry with another read's id/token).
        const visibleSnap = (() => { try { return safeConfirmSnapshot(latest.confirm); } catch { return null; } })();
        // Shape-validate the visible foreign confirm: an entry without a
        // finite id + string title/confirmLabel/message is invalid as a
        // visible prompt — skip/evict it (the branches below replace it,
        // promoting the next queued question or this entry) instead of
        // queueing behind it.
        const visibleToken = visibleSnap ? tokenForConfirmEntry(visibleSnap.entry, visibleSnap.id) : undefined;
        const visible = visibleSnap?.shapeValid && !isConfirmTokenSettled(visibleToken) ? visibleSnap.entry : null;
        const rawDetailed = queueSnapshotsDetailed(safeQueueOf(latest));
        const rawLiveSnaps = rawDetailed.snaps;
        if (confirmStateVersion !== versionAtUpdater) return {};
        if ((visibleSnap && isOwnEntry(visibleSnap.entry))
          || rawLiveSnaps.some((snap) => isOwnEntry(snap.entry))) return {};
        // Settled-check AFTER the snapshot reads and BEFORE publishing: a
        // reentrant getter/subscriber during those reads may have answered
        // this ask, and a settled ask must never be (re)published as a
        // phantom prompt.
        if (isConfirmTokenSettled(token)) return {};
        // Drop foreign queued entries squatting on this ask's id (they must
        // not block or impersonate it), malformed queued confirms (they
        // must not block the queue either); settled entries drop as before.
        const liveSnaps = rawLiveSnaps.filter((snap) => snap.shapeValid && !isConfirmTokenSettled(snap.token)
          && !(snap.id === entryId && !isOwnEntry(snap.entry)));
        const live = liveSnaps.map((snap) => snap.entry);
        if (rawDetailed.incomplete) {
          // This publish replaces the queue with the partial prefix (+ this
          // entry): every previously-known token the throwing iterator never
          // yielded is removed by THIS publish, so its ask must settle false
          // instead of hanging on an empty `prev` snapshot — but only once
          // the merge verifies applied (post-set below), never here inside
          // the updater. The resulting present set is exactly what the
          // branches below publish (visible kept/promoted head, live queue,
          // this entry); pinned ancestor publishes and this token are
          // excluded at settle time.
          const presentTokens = new Set<object>([token]);
          if (visible) {
            const t = tokenForConfirmEntryStrict(visible);
            if (t) presentTokens.add(t);
          }
          for (const liveEntry of live) {
            const t = tokenForConfirmEntryStrict(liveEntry);
            if (t) presentTokens.add(t);
          }
          suffixTokensHolder.tokens = [...knownUnsettledConfirmTokens.keys()]
            .filter((candidate) => !presentTokens.has(candidate));
        }
        if (visible) return { confirmQueue: [...live, entry] };
        if (live.length > 0) return { confirm: live[0], confirmQueue: [...live.slice(1), entry] };
        return { confirm: entry, confirmQueue: live };
      }));
      if (isConfirmTokenSettled(token)) {
        // Settled while publishing (e.g. a subscriber answered during the
        // set notification): if this entry nevertheless landed (its settle
        // ran before the publish applied), remove it now instead of
        // leaving a settled phantom visible/queued.
        const afterSettled = get();
        const settledVisible = (() => { try { return safeEntryWithId<ConfirmRequest>(afterSettled.confirm); } catch { return null; } })();
        if ((settledVisible && isOwnEntry(settledVisible.entry))
          || queueSnapshotsOf(safeQueueOf(afterSettled)).some((snap) => isOwnEntry(snap.entry))) {
          // The publish verified landed (this entry is present): the
          // collected suffix tokens may now settle.
          settleCollectedConfirmTokensAbsentFromCurrentState(suffixTokensHolder.tokens, new Set([token]));
          settlePublishedConfirm(token, entryId, false);
        }
        // Settled-during-publish ABSENT (or present-and-removed above):
        // mop up any other known token this publish dropped from state
        // instead of leaving its ask hanging.
        settleKnownConfirmTokensAbsentFromCurrentState();
        return;
      }
      const after = get();
      const afterVisible = (() => { try { return safeEntryWithId<ConfirmRequest>(after.confirm); } catch { return null; } })();
      if (afterVisible && isOwnEntry(afterVisible.entry)) {
        // This entry verified landed: settle the collected suffix tokens
        // (and the fresh mop-up set) only now.
        settleCollectedConfirmTokensAbsentFromCurrentState(suffixTokensHolder.tokens, new Set([token]));
        settleKnownConfirmTokensAbsentFromCurrentState(new Set([token]));
        return;
      }
      if (queueSnapshotsOf(safeQueueOf(after)).some((snap) => isOwnEntry(snap.entry))) {
        settleCollectedConfirmTokensAbsentFromCurrentState(suffixTokensHolder.tokens, new Set([token]));
        settleKnownConfirmTokensAbsentFromCurrentState(new Set([token]));
        return;
      }
    }
    // Retry exhaustion: never leave the ask's promise hanging. Settle it
    // false (through the token, unless a subscriber already settled it) and
    // clean up its token/resolver registrations.
    if (!isConfirmTokenSettled(token)) {
      settleConfirmByToken(token, false);
      rawResolversByToken.delete(token);
      knownUnsettledConfirmTokens.delete(token);
      if (tokenByConfirmId.get(entryId) === token) tokenByConfirmId.delete(entryId);
      try { tokenByConfirmEntry.delete(entry); } catch { /* identity lookup only */ }
    }
    // Retry-exhaustion mop-up: a publish that never landed may have dropped
    // other known tokens along the way (partial snapshots, aborted merges)
    // — settle any still absent from current state, never hang them.
    settleKnownConfirmTokensAbsentFromCurrentState();
  };

  /** Pin-aware wrapper: the token stays retention-pinned for the whole
   *  publish (see `pinnedConfirmTokens`), so an intervening notification
   *  (a later listener's unrelated set during the publish notification)
   *  cannot prune the settled tombstone before the publish's own
   *  settled-check observes it. */
  const publishAskConfirm = (entry: ConfirmRequest, entryId: number, token: object): void => {
    pinnedConfirmTokens.add(token);
    // Known-unsettled from publish start (with the pin, no gap): any later
    // snapshot that drops this token — complete or incomplete — orphan-
    // settles it through this set instead of hanging the ask.
    noteKnownConfirmToken(token, entryId);
    try {
      publishAskConfirmInner(entry, entryId, token);
    } finally {
      pinnedConfirmTokens.delete(token);
    }
  };

  return {
  toasts: [],
  confirm: null,
  confirmQueue: [],
  push: (toast) => {
    // Build the entry OUTSIDE the set: a throwing getter on the input (message/tone/
    // undo) aborts here and nothing is stored — the caller then gets no id (0)
    // instead of a phantom id for a toast that never landed.
    let snapshot: Omit<Toast, 'id' | 'tone'> & { tone?: ToastTone };
    let tone: ToastTone;
    try {
      if (!toast || typeof toast !== 'object') return 0;
      // Single-read snapshot: the spread reads each input getter ONCE into a
      // plain copy; the tone fallback then reads the COPY's data property —
      // a per-read-varying `tone` getter can never pair one read's value
      // with another read's decision.
      snapshot = { ...toast };
      // Validate the UI-required types on the snapshot (like
      // `safeToastWithId`/`snapshotToast`): a malformed message/tone/undo
      // would land a toast the UI discards while the caller got its id.
      tone = snapshot.tone ?? 'info';
      if (typeof snapshot.message !== 'string') return 0;
      if (tone !== 'info' && tone !== 'success' && tone !== 'error') return 0;
      if (snapshot.undo !== undefined && typeof snapshot.undo !== 'function') return 0;
      // NOTE: no id is allocated here. Allocation happens INSIDE each
      // publish attempt (below), validated against the occupied set of the
      // very state snapshot being published — an id allocated up front goes
      // stale the moment a reentrant getter seeds a toast at that id during
      // the updater reads, and the retry must revalidate, never reuse it.
    } catch { return 0; }
    // Guarded: a throwing subscriber must not reject the push (state was applied
    // before notification). Foreign null/throwing entries already in the list are
    // filtered per entry so the eviction scan never dereferences one.
    // Landed-check by ENTRY IDENTITY (object reference), never bare id: an
    // aborted attempt (`{}`) whose id a reentrant getter seeded during the
    // updater reads would otherwise read as "landed" and return that seeded
    // toast's id for a toast this push never published (dismiss would then
    // remove the seeded toast instead). Only OUR entry object counts.
    const entryLanded = (attemptEntry: Toast): boolean => {
      const landed = safeGetState();
      if (!landed) return false;
      const detailed = safeArraySnapshotDetailed(safeToastsOf(landed));
      // An incomplete read (e.g. the >10000 cap discarding the whole list)
      // cannot prove this entry landed — never read it as "gone".
      if (detailed.incomplete) return false;
      for (const candidate of detailed.items) {
        // Entry identity present in the CURRENT toasts: the very object this
        // attempt built. Identity alone proves it landed; the id the caller
        // returns comes from the ONE read it captured into its local — the
        // entry's `id` is never re-read here.
        if (candidate !== attemptEntry) continue;
        return true;
      }
      return false;
    };
    // Publish with the same version recheck/retry as the confirm paths: a
    // reentrant push (or seed) landing while the updater filters/evicts bumps
    // `confirmStateVersion`, and returning the list computed from the
    // pre-nested snapshot would overwrite (lose) that nested toast. Abort the
    // attempt (`{}`) on a moved version and recompute from the then-current
    // state; the still-present verify after each publish decides success.
    // Each attempt allocates its id at the publish moment (inside the
    // updater, against that snapshot's occupied ids) and builds its own
    // entry object, so a retry never reuses an id a nested seed now occupies.
    // Committed is verified AFTER the set attempt, never flagged inside
    // the updater: zustand runs the updater BEFORE merging its partial
    // into state (an `Object.assign` copy), so a throwing enumerable
    // getter on the live state throws during that merge — `safeSet`
    // swallows it, the state is left untouched, and a pre-merge flag
    // would return a phantom id for a toast that never landed. The
    // post-attempt verify below counts the push landed only when the
    // merge actually applied AND this attempt's entry object (with this
    // attempt's id) was published: present in the CURRENT toasts, or in
    // `seenToastEntries` (recorded by the reset subscription from the
    // published snapshot) when a subscriber synchronously dismissed /
    // evicted it during that same notification. Reference movement alone
    // never counts: a nested publish during the updater reads moves the
    // state/toasts references even when our own merge then throws before
    // applying (no notification, so nothing is ever seen), and treating
    // that movement as "landed" returned a phantom id for a toast that
    // never appeared. Never-seen entry: retry, ultimately return 0.
    let committedToastId: number | null = null;
    for (let attempt = 0; attempt < 10 && committedToastId === null; attempt += 1) {
      const attemptEntryHolder: { entry: Toast | null; intendedToasts: Toast[] | null } = { entry: null, intendedToasts: null };
      safeSet(() => set((state) => {
        const versionAtUpdater = confirmStateVersion;
        const existing: Toast[] = [];
        // Undo flags from the SAME single-read snapshots that kept each
        // entry (never a re-read of `.undo` during eviction, which a
        // per-read-varying getter could flip between reads).
        const existingUndo: boolean[] = [];
        const occupiedIds = new Set<number>();
        const detailed = safeArraySnapshotDetailed(safeToastsOf(state));
        // Incomplete read (e.g. the >10000 cap discarding the whole list):
        // publishing the truncated snapshot would drop every existing toast
        // unseen. Skip this publish (no-op); the retries ultimately
        // return 0 for it.
        if (detailed.incomplete) return {};
        for (const candidate of detailed.items) {
          // SINGLE read per entry per attempt: the occupied id and the kept
          // entry come from ONE snapshot, so a per-read-varying `id` getter
          // can never pair the occupied set's read with a different second
          // read that happens to equal `nextId` (allocating a duplicate id
          // the host then dedupes/dismisses together). Even a shape-invalid
          // entry's preserved id stays occupied.
          const snap = safeToastSnapshot(candidate);
          if (!snap) continue;
          occupiedIds.add(snap.id);
          if (snap.shapeValid) { existing.push(snap.toast); existingUndo.push(snap.undo); }
        }
        while (occupiedIds.has(nextId)) nextId += 1;
        const attemptEntry: Toast = { ...snapshot, tone, id: nextId++ };
        const toasts = [...existing, attemptEntry];
        const undoFlags = [...existingUndo, typeof snapshot.undo === 'function'];
        // Evict the oldest plain toasts first, but never the toast just pushed: it is the
        // newest entry and evicting it would return a phantom id the caller cannot dismiss.
        // An Undo toast is skipped while any older plain toast is evictable; when every
        // older toast carries Undo the list may exceed MAX_TOASTS (the new toast stays),
        // up to a hard cap where the oldest toast overall is evicted, Undo or not.
        while (toasts.length > MAX_TOASTS) {
          const at = toasts.findIndex((_, i) => i < toasts.length - 1 && !undoFlags[i]);
          if (at === -1) break;
          toasts.splice(at, 1);
          undoFlags.splice(at, 1);
        }
        while (toasts.length > HARD_MAX_TOASTS) { toasts.splice(0, 1); undoFlags.splice(0, 1); }
        if (confirmStateVersion !== versionAtUpdater) return {};
        // Record the intended publish only; committed is decided by the
        // post-merge verification below, not by the updater returning it.
        attemptEntryHolder.entry = attemptEntry;
        attemptEntryHolder.intendedToasts = toasts;
        return { toasts };
      }));
      // The id is returned only when THIS attempt's entry actually landed:
      // the entry OBJECT (and its id) present in the current toasts, or
      // recorded as seen in a published snapshot by the reset subscription
      // (landed-then-synchronously-dismissed/evicted during notification —
      // absent now, but it DID land, so return its id instead of retrying
      // up to 10 duplicate publishes). No reference-movement fallback — a
      // nested publish during the updater moves the state/toasts
      // references even when our merge throws before applying (never seen,
      // no notification), which previously satisfied a ref-based
      // landed-check and returned a phantom id. Never-seen: retry instead.
      const landedEntry = attemptEntryHolder.entry;
      // Read the published entry's id ONCE (guarded) into a local and use
      // ONLY that local from here on — never re-read `landedEntry.id` for
      // the landed comparison or the return value.
      let landedId: number | null = null;
      if (landedEntry) {
        try {
          const readId: unknown = landedEntry.id;
          if (typeof readId === 'number' && Number.isFinite(readId)) landedId = readId;
        } catch { landedId = null; }
      }
      if (landedEntry && landedId !== null && (entryLanded(landedEntry) || seenToastEntries.has(landedEntry))) {
        committedToastId = landedId;
        // Successful-publish mop-up: a reentrant `ask()` during the merge /
        // notification may have registered a token whose entry this publish
        // (or its notification cascade) dropped — settle it `false` from
        // the CURRENT state instead of leaving its promise hanging. A
        // token present in the then-current state is never settled here.
        settleKnownConfirmTokensAbsentFromCurrentState();
        return landedId;
      }
    }
    return committedToastId ?? 0;
  },
  // Guarded + shape-tolerant like push: a non-array `toasts` (external partial
  // reset) is reset to `[]` instead of throwing on `.filter`, null/throwing
  // entries are skipped, and one throwing subscriber cannot break the rest.
  dismiss: (id) => {
    // Same version recheck/retry as `push`: a reentrant push landing while the
    // updater filters must not be overwritten by the list computed from the
    // pre-nested snapshot. Abort (`{}`) on a moved version and recompute; the
    // still-present verify after each attempt decides completion.
    // The verify must also confirm the merge actually APPLIED (post-state
    // check): the updater runs before zustand merges its partial, so a
    // throwing enumerable getter on the live state throws during the merge
    // and `safeSet` swallows it with the state untouched — recording the
    // kept ids pre-merge and returning on them would leave the toast on
    // screen despite the dismiss. Unchanged state/toasts references after
    // an attempt therefore retry instead of returning.
    const TOASTS_READ_FAILED = { toastsReadFailed: true };
    const toastStillPresent = (rawToasts: unknown): boolean => {
      const detailed = safeArraySnapshotDetailed(rawToasts);
      // An incomplete read (e.g. the >10000 cap discarding the whole list)
      // cannot prove the target is gone: treat presence as unknown-present
      // so the caller retries instead of falsely reporting dismissal.
      if (detailed.incomplete) return true;
      for (const candidate of detailed.items) {
        const kept = safeToastWithId(candidate);
        if (kept && kept.id === id) return true;
      }
      return false;
    };
    for (let attempt = 0; attempt < 10; attempt += 1) {
      // The kept entries' ids from THIS attempt's single-read snapshots,
      // threaded out of the updater: the still-present verify must judge by
      // the very reads that built the published list. Re-reading ids from
      // the post-state (`safeEntryId`) pairs a second, possibly different
      // read with the filter's first read — a per-read-varying `id` getter
      // could keep reporting the target present (exhausting every retry
      // while the entry the filter kept rides along) or report it gone.
      const keptIdsHolder: { ids: number[] | null; intendedToasts: Toast[] | null } = { ids: null, intendedToasts: null };
      const stateBeforeAttempt = safeGetState();
      let toastsBeforeAttempt: unknown;
      try { toastsBeforeAttempt = stateBeforeAttempt ? stateBeforeAttempt.toasts : undefined; }
      catch { toastsBeforeAttempt = TOASTS_READ_FAILED; }
      safeSet(() => set((state) => {
        const versionAtUpdater = confirmStateVersion;
        let raw: unknown;
        try { raw = state.toasts; } catch {
          if (confirmStateVersion !== versionAtUpdater) return {};
          keptIdsHolder.ids = [];
          keptIdsHolder.intendedToasts = [];
          return { toasts: keptIdsHolder.intendedToasts };
        }
        if (!safeIsArray(raw)) {
          // A non-array iterable whose read exceeds the cap is a read
          // FAILURE, not an empty reset: skip the publish (keep it).
          if (safeArraySnapshotDetailed(raw).incomplete) return {};
          if (confirmStateVersion !== versionAtUpdater) return {};
          keptIdsHolder.ids = [];
          keptIdsHolder.intendedToasts = [];
          return { toasts: keptIdsHolder.intendedToasts };
        }
        const detailed = safeArraySnapshotDetailed(raw);
        // Incomplete read (e.g. the >10000 cap discarding the whole list):
        // publishing the filtered truncated snapshot would wipe every
        // toast. Skip this publish (keep the list) and retry instead.
        if (detailed.incomplete) return {};
        const toasts: Toast[] = [];
        const keptIds: number[] = [];
        for (const candidate of detailed.items) {
          const kept = safeToastWithId(candidate);
          if (kept && kept.id !== id) { toasts.push(kept.toast); keptIds.push(kept.id); }
        }
        if (confirmStateVersion !== versionAtUpdater) return {};
        keptIdsHolder.ids = keptIds;
        keptIdsHolder.intendedToasts = toasts;
        return { toasts };
      }));
      if (keptIdsHolder.ids !== null) {
        // Verify the merge actually applied before returning: the intended
        // array in the post-state is exactly the filtered list (target gone
        // by construction, judged by the snapshot reads that built it), and
        // a different post-array means our publish landed and was then
        // superseded during its notification — still gone unless that
        // superseding publish re-seeded the target, which the presence
        // check catches for a retry. Unchanged references mean the merge
        // threw (state untouched): fall through to retry, and ultimately
        // to the force-filter fallback below.
        const after = safeGetState();
        if (!after) return;
        let toastsAfterAttempt: unknown;
        try { toastsAfterAttempt = after.toasts; } catch { toastsAfterAttempt = TOASTS_READ_FAILED; }
        if (toastsAfterAttempt === keptIdsHolder.intendedToasts) {
          // Successful-publish mop-up (see `push`): a reentrant `ask()`
          // during the merge must not hang if its entry is absent now.
          settleKnownConfirmTokensAbsentFromCurrentState();
          return;
        }
        if (after !== stateBeforeAttempt && toastsAfterAttempt !== toastsBeforeAttempt) {
          if (!toastStillPresent(toastsAfterAttempt)) {
            settleKnownConfirmTokensAbsentFromCurrentState();
            return;
          }
        }
        // Merge never applied (or the target was re-seeded): retry.
      } else {
        const after = safeGetState();
        if (!after) return;
      }
      // Aborted/non-applied attempt: recompute from the then-current state.
    }
    // Retry exhaustion: every guarded attempt aborted, which must not leave
    // the toast on screen silently forever. Force-filter the target out
    // UNCONDITIONALLY (no version recheck), keeping every other readable
    // toast exactly as the guarded attempts would have.
    try {
      const forceHolder: { intendedToasts: Toast[] | null } = { intendedToasts: null };
      const stateBeforeForce = safeGetState();
      let toastsBeforeForce: unknown;
      try { toastsBeforeForce = stateBeforeForce ? stateBeforeForce.toasts : undefined; }
      catch { toastsBeforeForce = TOASTS_READ_FAILED; }
      safeSet(() => set((state) => {
        let raw: unknown;
        try { raw = state.toasts; } catch { forceHolder.intendedToasts = []; return { toasts: forceHolder.intendedToasts }; }
        if (!safeIsArray(raw)) {
          // Incomplete read (cap): keep the list, never wipe it.
          if (safeArraySnapshotDetailed(raw).incomplete) return {};
          forceHolder.intendedToasts = []; return { toasts: forceHolder.intendedToasts };
        }
        const detailed = safeArraySnapshotDetailed(raw);
        // Incomplete read: the force publish must not wipe the list either.
        if (detailed.incomplete) return {};
        const toasts: Toast[] = [];
        for (const candidate of detailed.items) {
          const kept = safeToastWithId(candidate);
          if (kept && kept.id !== id) toasts.push(kept.toast);
        }
        forceHolder.intendedToasts = toasts;
        return { toasts };
      }));
      // Verify the force merge applied; a throwing enumerable getter on the
      // live state makes EVERY merge (the retries above and this one) throw
      // before applying, leaving the toast in place. Last resort: a
      // replace-mode set, which installs the new state directly without
      // copying the poisoned one — built field-by-field from individually
      // read known keys so no enumerable getter on the old state is read.
      const afterForce = safeGetState();
      if (afterForce) {
        let toastsAfterForce: unknown;
        try { toastsAfterForce = afterForce.toasts; } catch { toastsAfterForce = TOASTS_READ_FAILED; }
        const forceApplied = toastsAfterForce === forceHolder.intendedToasts
          || (afterForce !== stateBeforeForce && toastsAfterForce !== toastsBeforeForce);
        if (forceApplied && !toastStillPresent(toastsAfterForce)) {
          settleKnownConfirmTokensAbsentFromCurrentState();
          return;
        }
        if (forceApplied && toastsAfterForce === forceHolder.intendedToasts) {
          settleKnownConfirmTokensAbsentFromCurrentState();
          return;
        }
        // Capture the live token/resolver records BEFORE the replace
        // fallback below: when a `confirm`/`confirmQueue` getter throws,
        // the fallback's `field(...) ??` defaults install `null`/`[]` and
        // DROP the live asks those fields held — and the reset
        // subscription that would normally orphan-settle asks dropped by
        // a publish reads `prev` through the same throwing getters, sees
        // an empty COMPLETE snapshot, and settles nothing, so those asks
        // hang forever. The raw-resolver map (unioned with the known-
        // unsettled set) is the authoritative record of live asks that
        // survives unreadable state fields; the dropped subset is settled
        // `false` explicitly after the fallback installs empty (below).
        const fallbackTokenRecords: object[] = [];
        {
          const seenFallbackTokens = new Set<object>();
          for (const token of knownUnsettledConfirmTokens.keys()) {
            if (!seenFallbackTokens.has(token)) { seenFallbackTokens.add(token); fallbackTokenRecords.push(token); }
          }
          for (const token of rawResolversByToken.keys()) {
            if (!seenFallbackTokens.has(token)) { seenFallbackTokens.add(token); fallbackTokenRecords.push(token); }
          }
        }
        let droppedFallbackTokens: object[] = [];
        safeSet(() => set((state) => {
          let raw: unknown;
          try { raw = state.toasts; } catch { raw = undefined; }
          let toasts: Toast[] = [];
          if (safeIsArray(raw)) {
            const detailed = safeArraySnapshotDetailed(raw);
            // Incomplete read (e.g. the >10000 cap): keep the list verbatim
            // instead of installing the truncated snapshot as a wipe.
            if (detailed.incomplete) {
              toasts = raw as Toast[];
            } else {
              for (const candidate of detailed.items) {
                const kept = safeToastWithId(candidate);
                if (kept && kept.id !== id) toasts.push(kept.toast);
              }
            }
          } else if (safeArraySnapshotDetailed(raw).incomplete) {
            // Non-array iterable past the cap: keep it verbatim too.
            toasts = raw as Toast[];
          }
          const field = (key: keyof FeedbackState): unknown => {
            try { return state[key]; } catch { return undefined; }
          };
          // Action fields: a throwing getter (or a foreign reset that
          // dropped/replaced the action with a non-function) must NOT be
          // installed verbatim — `undefined` here would break the store
          // surface for every later caller. Fall back to the ORIGINAL
          // actions captured at creation; a readable function (including a
          // foreign replacement) is kept as-is.
          const actionField = (key: 'push' | 'dismiss' | 'ask' | 'answer'): unknown => {
            const value = field(key);
            return typeof value === 'function' ? value : originalFeedbackActions[key];
          };
          const confirmField = field('confirm');
          const queueField = field('confirmQueue');
          // A nullish field installs its empty default (`null` / `[]`)
          // below, dropping whatever live asks it held unreadably. Work
          // out which captured asks that drops: every captured token the
          // PRESERVED (readable, installed-verbatim) fields do not carry.
          // Both fields readable preserves everything and drops nothing;
          // one field defaulting drops only the asks not preserved by the
          // other. Threaded out and settled after this set applies.
          if (confirmField == null || queueField == null) {
            const preservedFallbackTokens = new Set<object>();
            try {
              if (confirmField != null) {
                const confirmSnap = safeEntryWithId<ConfirmRequest>(confirmField);
                if (confirmSnap) {
                  const preservedToken = tokenForConfirmEntry(confirmSnap.entry, confirmSnap.id);
                  if (preservedToken) preservedFallbackTokens.add(preservedToken);
                }
              }
            } catch { /* an unreadable preserved field preserves nothing */ }
            try {
              if (queueField != null) {
                for (const snap of queueSnapshotsOf(queueField)) {
                  if (snap.token) preservedFallbackTokens.add(snap.token);
                }
              }
            } catch { /* an unreadable preserved field preserves nothing */ }
            droppedFallbackTokens = fallbackTokenRecords.filter(
              (token) => !preservedFallbackTokens.has(token),
            );
          }
          return {
            toasts,
            confirm: confirmField ?? null,
            confirmQueue: queueField ?? [],
            push: actionField('push'),
            dismiss: actionField('dismiss'),
            ask: actionField('ask'),
            answer: actionField('answer'),
          } as FeedbackState;
        }, true));
        // The replace installed: settle every ask it dropped `false`
        // explicitly (see the capture above) — but ONLY if still absent on
        // a FRESH presence recheck: the captured dropped set was computed
        // inside the replace updater, and a reentrant publish during that
        // replace's notification may have re-seeded one of those asks
        // (same token object present again), which must never be settled
        // `false` by this older fallback. Unknown presence (a throwing
        // `getState()` / a version that kept moving through the recheck)
        // is not absence, so nothing settles for that token here. Pinned
        // tokens belong to a publish still in flight on an ancestor
        // stack frame — its own publish path settles it — so they are
        // skipped here.
        for (const token of droppedFallbackTokens) {
          try {
            if (pinnedConfirmTokens.has(token)) continue;
            const freshInfo = freshPresentConfirmInfoOfCurrentState();
            if (!freshInfo) continue;
            if (freshInfo.tokens.has(token)) continue;
            if (!settleConfirmByToken(token, false)) knownUnsettledConfirmTokens.delete(token);
          } catch { /* per-token isolation: keep settling the rest */ }
        }
        // The replace fallback may have installed `confirm: null` while
        // preserving a non-empty queue (an unreadable visible field reads
        // as nullish and defaults slot-empty, a readable queue installs
        // verbatim). The reset subscription cannot rescue that shape: its
        // `prev` reads through the same throwing getters, so no cleared-
        // head snapshot ever forms. Explicitly promote the queue head here
        // (token-guarded: only a shape-valid, unsettled head, and never on
        // an incomplete queue snapshot) whenever the slot is empty.
        try {
          let promoted = false;
          for (let attempt = 0; attempt < 10 && !promoted; attempt += 1) {
            const versionAtCompute = confirmStateVersion;
            const freshState = safeGetState();
            if (!freshState) break;
            const visibleSnap = (() => { try { return safeConfirmSnapshot(freshState.confirm); } catch { return null; } })();
            const visibleToken = visibleSnap ? tokenForConfirmEntry(visibleSnap.entry, visibleSnap.id) : undefined;
            if (visibleSnap?.shapeValid && !isConfirmTokenSettled(visibleToken)) break;
            const detailedQueue = queueSnapshotsDetailed(safeQueueOf(freshState));
            if (confirmStateVersion !== versionAtCompute) continue;
            if (detailedQueue.incomplete) break;
            const live = detailedQueue.snaps
              .filter((snap) => snap.shapeValid && !isConfirmTokenSettled(snap.token))
              .map((snap) => snap.entry);
            if (live.length === 0) break;
            const headToPromote = live[0];
            safeSet(() => set({ confirm: headToPromote, confirmQueue: live.slice(1) }));
            const afterPromotion = safeGetState();
            if (afterPromotion) {
              const visibleAfter = (() => { try { return safeEntryWithId<ConfirmRequest>(afterPromotion.confirm); } catch { return null; } })();
              if (visibleAfter && visibleAfter.entry === headToPromote) promoted = true;
              else {
                const headToken = tokenForConfirmEntryStrict(headToPromote);
                if (headToken && isConfirmTokenSettled(headToken)) promoted = true;
              }
            }
          }
        } catch { /* the promotion fallback is best-effort */ }
        // Replace-promotion mop-up: the replace-mode install (and any
        // promotion publish above) is a successful publish path — a
        // reentrant `ask()` during those merges must not hang when its
        // entry is absent from the then-current state. Tokens still
        // present (e.g. the promoted head) are never settled here, and
        // pinned in-flight publishes are skipped by the mop-up itself.
        settleKnownConfirmTokensAbsentFromCurrentState();
      }
    } catch { /* a dismiss never throws to its caller */ }
  },
  ask: (request) => new Promise<boolean>((rawResolve) => {
    let id: number | null = null;
    let token: object | null = null;
    try {
      // A null/non-object request can never be published: resolve false.
      if (!request || typeof request !== 'object') { rawResolve(false); return; }
      // Allocate an id no foreign visible/queued confirm currently occupies:
      // a foreign entry seeded at the next id must not share (and thereby
      // block/impersonate) this ask's id — skip past occupied ids.
      try {
        const occupiedIds = new Set<number>();
        // Recheck `confirmStateVersion` after the snapshot and RETRY the
        // allocation when it moved: a reentrant getter seeding the visible
        // confirm (with id == nextId) during these reads bumps the version
        // (via the reset subscription) — without the recheck that seeded id
        // is missed and this ask collides with it.
        let snapshotStable = false;
        for (let attempt = 0; attempt < 10; attempt += 1) {
          occupiedIds.clear();
          const versionAtAlloc = confirmStateVersion;
          const currentState = get();
          const visibleAtAlloc = (() => { try { return safeEntryWithId<ConfirmRequest>(currentState.confirm); } catch { return null; } })();
          if (visibleAtAlloc) occupiedIds.add(visibleAtAlloc.id);
          for (const snap of queueSnapshotsOf(safeQueueOf(currentState))) occupiedIds.add(snap.id);
          if (confirmStateVersion === versionAtAlloc) { snapshotStable = true; break; }
        }
        // Retries exhausted on an unstable snapshot: the occupied set is
        // stale and may miss an id seeded mid-read — allocating the next
        // counter could collide with it and let one prompt impersonate
        // another. Fail safely: publish nothing and resolve false (the safe
        // default for a destructive confirmation) rather than proceeding
        // with a potentially colliding id. Nothing is registered yet, so
        // there is nothing to clean up.
        if (!snapshotStable) { rawResolve(false); return; }
        while (occupiedIds.has(nextId)) nextId += 1;
      } catch { rawResolve(false); return; }
      id = nextId++;
      const entryId = id;
      // Settlement is keyed by this per-ask token object, not the bare id.
      // Clear any pre-existing settled/token record for the freshly allocated
      // id FIRST (a foreign entry seeded at a future id must not poison this
      // ask), then install this ask's token as the id's current registration.
      token = {};
      const askToken = token;
      const previousToken = tokenByConfirmId.get(entryId);
      if (previousToken) {
        settledConfirmTokens.delete(previousToken);
        rawResolversByToken.delete(previousToken);
        tokenByConfirmId.delete(entryId);
      }
      // The published `resolve` IS the internal settle: it settles via the raw
      // token map AND removes/promotes this entry (never the raw promise
      // resolver alone, which would strand a phantom prompt). Internal
      // settling never calls a foreign replacement of this function, so a
      // mutated entry cannot hijack the promise.
      const entry: ConfirmRequest = {
        ...request,
        id: entryId,
        resolve: (ok) => { settlePublishedConfirm(askToken, entryId, ok); },
      };
      // Shape-validate the snapshotted entry itself (plain data props from
      // the spread above, read once): a request whose title/confirmLabel is
      // missing or non-string, or whose message is present-but-non-string,
      // can never render — resolve false instead of publishing a malformed
      // prompt that would block the queue. Nothing is registered yet, so
      // there is nothing to clean up beyond the id allocation.
      if (typeof entry.title !== 'string' || typeof entry.confirmLabel !== 'string'
        || (entry.message !== undefined && typeof entry.message !== 'string')) {
        rawResolve(false);
        return;
      }
      try { tokenByConfirmEntry.set(entry, askToken); } catch { /* identity lookup falls back to the id map */ }
      tokenByConfirmId.set(entryId, askToken);
      rawResolversByToken.set(askToken, rawResolve);
      // Never replace the visible question: it resolves false today, and a click or Enter
      // aimed at it could land on the replacement. Queue behind it instead.
      // `confirmQueue`/`confirm` are guarded: an external partial reset may have
      // dropped them or seeded throwing getters. Settled questions (resolved by a
      // reset) are dropped here too: promoting a settled head would show a phantom
      // prompt whose answer can never settle its promise again. The decision is
      // recomputed from the current state at publish time (`publishAskConfirm`).
      publishAskConfirm(entry, entryId, askToken);
    } catch {
      // Throwing getters on the request, a throwing `get()`, etc.: the executor
      // must never reject this promise — settle it false and clean the map up.
      if (token) {
        rawResolversByToken.delete(token);
        knownUnsettledConfirmTokens.delete(token);
        if (id !== null && tokenByConfirmId.get(id) === token) tokenByConfirmId.delete(id);
      }
      try { rawResolve(false); } catch { /* ignore */ }
    }
  }),
  answer: (ok, id) => {
    try {
      // The targeted entry/token from the latest attempt that DID snapshot the
      // addressed prompt (identity only — no entry getters are re-read), kept
      // so retry exhaustion can still settle instead of hanging the promise.
      let lastTarget: { entry: ConfirmRequest; targetId: number; token: object | undefined } | null = null;
      for (let attempt = 0; attempt < 10; attempt += 1) {
        const versionAtCompute = confirmStateVersion;
        const state = safeGetState();
        if (!state) {
          // Version moved during the read: the null state is stale —
          // recompute from the then-current state instead of dropping
          // the answer on a snapshot that never proved itself stable.
          if (confirmStateVersion !== versionAtCompute) continue;
          return;
        }
        // Single-read snapshot of the visible entry + its id (never re-read).
        const currentSnap = (() => { try { return safeEntryWithId<ConfirmRequest>(state.confirm); } catch { return null; } })();
        if (!currentSnap || id !== currentSnap.id) {
          // Same version-stability recheck on the early return: an entry
          // getter that reentrantly seeded/replaced the visible prompt
          // during the snapshot bumps the version, and answering (or
          // dropping) against that stale null/mismatch snapshot would
          // lose this answer — retry from the then-current state. Only a
          // version-stable null/mismatch is a genuine "not this prompt".
          if (confirmStateVersion !== versionAtCompute) continue;
          return;
        }
        lastTarget = {
          entry: currentSnap.entry,
          targetId: currentSnap.id,
          token: tokenForConfirmEntryStrict(currentSnap.entry),
        };
        // A reentrant change during the snapshot reads: recompute from the
        // then-current state instead of answering against a stale view.
        if (confirmStateVersion !== versionAtCompute) continue;
        // `settlePublishedConfirm` settles via the token map FIRST (before the
        // publishing set): a subscriber throwing during `set`, a null queue
        // entry, or a throwing foreign `resolve` must not hang the caller —
        // promise callbacks still run after this synchronous block, so the
        // reset-detection subscription below (which sees the token already
        // settled) cannot resolve this one `false` first. Settled heads a
        // reset left queued are dropped by `liveQueueOf`, never promoted.
        // Token-strict ONLY here in `answer()`: derive the visible entry's
        // token by WeakMap identity, NEVER via the `tokenByConfirmId` fallback.
        // A foreign entry seeded with a queued ask's id would otherwise borrow
        // that ask's registration and clicking it would settle (and discard)
        // the still-queued real ask. With no WeakMap token the entry is
        // foreign: strict mode evicts exactly that entry object (promoting
        // the queue behind it) and settles nothing.
        settlePublishedConfirm(
          lastTarget.token,
          currentSnap.id,
          ok,
          { foreignEntry: currentSnap.entry },
        );
        return;
      }
      // Retry exhaustion (the version kept moving under every snapshot): never
      // drop the answer silently — its promise would hang forever. Force-settle
      // with the CALLER's outcome `ok` (like `settlePublishedConfirm`'s own
      // exhaustion fallback), not a hardcoded `false`: by its captured
      // identity token when it has one (the token map needs no further entry
      // reads), else through the strict foreign-entry eviction for exactly
      // the captured entry object.
      if (lastTarget) {
        if (lastTarget.token) {
          // Settle by token first (guaranteed, no entry reads), then let the
          // published-settle path evict/promote past the settled entry.
          settleConfirmByToken(lastTarget.token, ok);
          settlePublishedConfirm(lastTarget.token, lastTarget.targetId, ok, { foreignEntry: lastTarget.entry });
        } else {
          settlePublishedConfirm(undefined, lastTarget.targetId, ok, { foreignEntry: lastTarget.entry });
        }
      }
    } catch { /* an answer never throws to its caller (click / Enter / Escape) */ }
  },
  };
});

// Capture the original actions at creation (see `originalFeedbackActions`):
// each read is individually guarded so a throwing state accessor at module
// load leaves that slot null instead of aborting module evaluation.
try {
  const initialState = useFeedback.getState();
  try { originalFeedbackActions.push = initialState.push; } catch { /* keep null */ }
  try { originalFeedbackActions.dismiss = initialState.dismiss; } catch { /* keep null */ }
  try { originalFeedbackActions.ask = initialState.ask; } catch { /* keep null */ }
  try { originalFeedbackActions.answer = initialState.answer; } catch { /* keep null */ }
} catch { /* a throwing getState() at load leaves all slots null */ }

// An external `setState` reset (tests, a future reset action) can drop the visible or
// queued confirm without going through `answer`; resolve any such orphan `false`
// instead of leaving its promise pending forever — via the raw map only, per entry,
// so one foreign/throwing entry cannot abort orphan settling for the rest (nor the
// promotion/prune below). Requests still present in the new state, and ones `answer`
// already settled, are left alone.
useFeedback.subscribe((state, prev) => {
  confirmStateVersion += 1;
  // Known-token snapshot BEFORE any entry reads in this pass: a reentrant ask
  // landing during those reads registers its token afterwards and must never
  // be orphan-settled by this (older) notification's incomplete-snapshot rescue.
  const knownAtSubscriptionStart = [...knownUnsettledConfirmTokens.keys()];
  // Record this published snapshot's toast entry OBJECTS before anything
  // below can settle/promote (and before a later subscriber in this same
  // notification can dismiss/evict them): `push`'s landed-verify reads this
  // set from the `state` snapshot passed here, never from a fresh read, so
  // landed-then-synchronously-gone still counts as landed. See
  // `seenToastEntries`.
  noteSeenToastEntries(state, prev);
  try {
    const present = new Set<number>();
    const presentTokens = new Set<object>();
    const notePresent = (snap: { entry: ConfirmRequest; id: number } | null): void => {
      if (!snap) return;
      present.add(snap.id);
      // Token-strict presence: a same-id foreign replacement must not lend
      // the dropped ask's token (bare-id fallback) and thereby count as it.
      const token = tokenForConfirmEntryStrict(snap.entry);
      if (token) { presentTokens.add(token); noteKnownConfirmToken(token, snap.id); }
    };
    // Single-read snapshots: the visible entry is captured ONCE here as a
    // full snapshot (id + shape validity from the same read) and that same
    // capture decides presence, missing-ness, slot liveness and the
    // branches below — no second `safeConfirmSnapshot` read of `id` later
    // in this pass (a per-read-varying `id` getter could otherwise pair
    // one read's id with another read's shape).
    const stateConfirmSnap = (() => { try { return safeConfirmSnapshot(state.confirm); } catch { return null; } })();
    notePresent(stateConfirmSnap);
    const stateQueueDetailed = safeArraySnapshotDetailed((() => { try { return state.confirmQueue; } catch { return []; } })());
    const stateQueue = stateQueueDetailed.items;
    for (const queued of stateQueue) notePresent(safeEntryWithId<ConfirmRequest>(queued));

    const prevConfirmSnap = (() => { try { return safeEntryWithId<ConfirmRequest>(prev.confirm); } catch { return null; } })();
    const prevConfirmId = prevConfirmSnap?.id ?? null;
    const prevConfirmToken = prevConfirmSnap
      ? tokenForConfirmEntry(prevConfirmSnap.entry, prevConfirmSnap.id) : undefined;
    const prevQueueDetailed = safeArraySnapshotDetailed((() => { try { return prev.confirmQueue; } catch { return []; } })());
    const prevQueue = prevQueueDetailed.items;
    const stateConfirmMissing = !stateConfirmSnap;
    // TOKEN-STRICT identity of the cleared visible head: `prevConfirmToken`
    // above falls back to the bare-id registration, so a FOREIGN visible
    // entry's token is either undefined (no registration at all) or BORROWED
    // from a real ask squatting on the same id (typically a queued ask).
    // Neither makes it an unsettled real head: flushing the queue false
    // for it would discard real queued asks that were only ever queued
    // behind a foreign entry nobody could answer. A foreign head is
    // evicted like `answer()` evicts one — promote the queue head.
    const prevConfirmStrictToken = prevConfirmSnap
      ? tokenForConfirmEntryStrict(prevConfirmSnap.entry) : undefined;
    // Current slot liveness: an INVALID occupant (shape-invalid entry, or
    // a settled phantom still sitting visible) is as absent as an empty
    // slot for the promotion/flush triggers below — the old
    // `stateConfirmMissing` (no readable-id snapshot) missed a
    // shape-invalid occupant entirely, stranding the queue behind it.
    const stateSlotLive = !!stateConfirmSnap?.shapeValid
      && !isConfirmTokenSettled(stateConfirmSnap
        ? tokenForConfirmEntry(stateConfirmSnap.entry, stateConfirmSnap.id) : undefined);
    const stateSlotEmptyOrInvalid = stateConfirmMissing || !stateSlotLive;
    const stateQueueNonEmpty = stateQueue.length > 0;
    // Foreign/invalid-head promotion also fires when the PREVIOUS slot held
    // no readable snapshot at all (empty, or an invalid no-id occupant)
    // and a queue is now stranded behind an empty/invalid current slot:
    // there is no real head whose clearance would flush the queue, so the
    // queue head promotes instead.
    const clearedForeignWithoutPromotion = stateSlotEmptyOrInvalid && stateQueueNonEmpty
      && (prevConfirmSnap === null || prevConfirmStrictToken === undefined);
    // Capture the partial-reset shape BEFORE the orphan loop below settles the
    // dropped visible request (which would make this check see it as settled):
    // visible cleared, queue left behind, no promotion — see the branch below.
    // A foreign/borrowed head (strict token undefined) is NOT this shape.
    const clearedWithoutPromotion = stateSlotEmptyOrInvalid && prevConfirmId !== null
      && prevConfirmStrictToken !== undefined && !isConfirmTokenSettled(prevConfirmToken);
    // A cleared visible confirm that had ALREADY settled (its answer landed, but
    // the promotion was dropped by the same reset) is also a clear without
    // promotion — except its queued questions must be PROMOTED, not resolved
    // false: the visible answer already settled the head of the line.
    const clearedSettledWithoutPromotion = stateSlotEmptyOrInvalid && prevConfirmId !== null && isConfirmTokenSettled(prevConfirmToken);
    const prevSnapshots: Array<{ entry: ConfirmRequest; id: number; token: object | undefined }> = [
      ...(prevConfirmSnap ? [{ entry: prevConfirmSnap.entry, id: prevConfirmSnap.id, token: prevConfirmToken }] : []),
      // Token-strict prev tokens: a prev foreign/clone entry squatting on a
      // real ask's id must not borrow that ask's token for the presence
      // comparison below (it would read as still-present via presentTokens).
      ...queueSnapshotsOf(prevQueue, true),
    ];
    for (const snap of prevSnapshots) {
      try {
        // Presence is token-based, not bare-id-based: a foreign entry now
        // squatting on this snap's id must not keep the dropped ask's
        // promise pending forever (its token is what is absent). Only a
        // token-less (foreign) snap falls back to id presence.
        const stillPresent = snap.token ? presentTokens.has(snap.token) : present.has(snap.id);
        if (isConfirmTokenSettled(snap.token) || stillPresent) continue;
        // Fresh recheck before orphan-settling from the stale (state, prev)
        // snapshots above: entry getters read during this pass can
        // reentrantly re-seed this very entry behind a live prompt, and the
        // stale presence sets would still read it as dropped. Only settle
        // when a version-stable fresh read proves it absent everywhere
        // (unknown presence — null state / version never settling — settles
        // nothing).
        const freshInfo = freshPresentConfirmInfoOfCurrentState();
        if (!freshInfo) continue;
        const freshPresent = snap.token ? freshInfo.tokens.has(snap.token) : freshInfo.ids.has(snap.id);
        if (freshPresent) continue;
        if (snap.token) settleConfirmByToken(snap.token, false);
        else settleConfirmById(snap.id, false);
      } catch { /* per-entry isolation: keep settling the rest */ }
    }
    // Incomplete-snapshot rescue: when either side's queue iteration threw
    // after yielding a prefix, the `prev` loop above (and `presentTokens`)
    // never saw the suffix entries — but their tokens are in the known set
    // captured at entry. Settle every known token absent from the present
    // (partial) snapshot as `false` here: the notification/publish that made
    // the suffix unreachable settles it, so no ask hangs on an empty prev.
    if (stateQueueDetailed.incomplete || prevQueueDetailed.incomplete) {
      // Fresh recheck per token (like the prev loop above): `presentTokens`
      // is the stale snapshot from this notification's entry reads, and a
      // reentrant getter during those reads may have re-seeded a known token
      // behind a live prompt — settling it `false` unseen from the stale set
      // would resolve a prompt that is in fact present. Candidates stay the
      // entry-snapshot `knownAtSubscriptionStart` (tokens registered after
      // this notification started are never settled by it); a token is
      // settled only when a version-stable fresh read proves it absent from
      // the current visible/queued state (unknown settles nothing).
      for (const token of knownAtSubscriptionStart) {
        try {
          if (pinnedConfirmTokens.has(token)) continue;
          if (!knownUnsettledConfirmTokens.has(token)) continue;
          const freshInfo = freshPresentConfirmInfoOfCurrentState();
          if (!freshInfo) continue;
          if (freshInfo.tokens.has(token)) continue;
          if (!settleConfirmByToken(token, false)) knownUnsettledConfirmTokens.delete(token);
        } catch { /* per-token isolation: keep settling the rest */ }
      }
    }
    // A partial external reset (`confirm` cleared, queue left behind, no promotion):
    // the queued questions are now invisible with nothing to promote them, so resolve
    // them `false` instead of leaving their promises pending forever. A promotion
    // (new `confirm` present) or a genuine `answer` (visible id already settled, and
    // the next question promoted) must not trigger this.
    // Whether a candidate state's visible slot holds a live prompt (shape-valid,
    // unsettled): the retry guard below — a reentrant ask that landed during the
    // entry-getter reads already promoted/queued correctly through its own
    // publish, so this older notification must abort instead of overwriting it
    // with a queue computed from the pre-ask snapshot.
    const confirmSlotOccupiedIn = (candidate: FeedbackState): boolean => {
      try {
        const snap = (() => { try { return safeConfirmSnapshot(candidate.confirm); } catch { return null; } })();
        if (!snap?.shapeValid) return false;
        return !isConfirmTokenSettled(tokenForConfirmEntry(snap.entry, snap.id));
      } catch { return false; }
    };
    const currentConfirmSlotOccupied = (): boolean => {
      const fresh = safeGetState();
      return fresh ? confirmSlotOccupiedIn(fresh) : false;
    };
    if (clearedSettledWithoutPromotion || clearedForeignWithoutPromotion) {
      // Promote the oldest unsettled queued question (dropping any settled heads
      // a reset left queued) so the queue keeps moving instead of stranding
      // behind the cleared, already-settled visible confirm — or behind a
      // cleared FOREIGN head (no strict token of its own), which is likewise
      // evicted without flushing the real asks queued behind it. The nested `set`
      // re-runs this subscription with `prev.confirm` already null, so this
      // cannot loop.
      // Version-rechecked retry like the other publish paths: building the live
      // queue reads entry getters, and a reentrant `ask()` during those reads
      // publishes its own entry (bumping the version). Publishing the stale
      // liveQueue then would overwrite that ask (and orphan-settle it `false`
      // unseen) — recheck the version after building the publish and recompute
      // from the then-current state; if the nested ask already filled the slot,
      // abort (its publish promoted the queue head itself).
      let promotionSettled = false;
      for (let attempt = 0; attempt < 10 && !promotionSettled; attempt += 1) {
        const versionAtCompute = confirmStateVersion;
        const freshState = safeGetState() ?? state;
        const freshVisibleOccupied = confirmSlotOccupiedIn(freshState);
        const freshQueueDetailed = safeArraySnapshotDetailed(safeQueueOf(freshState));
        // Incomplete queue read: the snapshot is only a prefix of the
        // queue (its iterator threw/capped), so promoting from it (or
        // publishing `liveQueue.slice(1)`) would strand/drop the unseen
        // suffix. Break out fail-closed — mark settled so the
        // retry-exhaustion fallback below does not publish from the same
        // partial read either; a later complete notification re-promotes.
        if (freshQueueDetailed.incomplete) { promotionSettled = true; break; }
        const freshQueue = freshQueueDetailed.items;
        const liveQueue = liveQueueOf(freshQueue);
        if (confirmStateVersion !== versionAtCompute) {
          if (currentConfirmSlotOccupied()) promotionSettled = true;
          continue;
        }
        if (freshVisibleOccupied) { promotionSettled = true; break; }
        if (liveQueue.length > 0) {
          const headToPromote = liveQueue[0];
          safeSet(() => useFeedback.setState({ confirm: headToPromote, confirmQueue: liveQueue.slice(1) }));
          // Verify the merge actually APPLIED before settling: `safeSet`
          // swallows a throwing enumerable getter's merge failure with the
          // state untouched, and unconditionally marking settled then left
          // the head stranded queued behind the cleared slot forever.
          // Promoted = the head object is now the visible confirm, or it
          // was answered during the publish notification (settled token —
          // the promotion landed and was consumed). Anything else (merge
          // threw, slot taken by a nested ask) retries from current state.
          const afterPromotion = safeGetState();
          let promoted = false;
          if (afterPromotion) {
            const visibleAfterPromotion = (() => { try { return safeEntryWithId<ConfirmRequest>(afterPromotion.confirm); } catch { return null; } })();
            if (visibleAfterPromotion && visibleAfterPromotion.entry === headToPromote) {
              promoted = true;
            } else {
              const headToken = tokenForConfirmEntryStrict(headToPromote);
              if (headToken && isConfirmTokenSettled(headToken)) promoted = true;
            }
          }
          if (promoted) {
            promotionSettled = true;
            // Mop-up (like the publish paths at the settle/publish sites):
            // the promotion merge can overwrite a reentrant ask that
            // landed DURING the merge (`Object.assign` getter re-entry)
            // — that token registered after this pass's
            // `knownAtSubscriptionStart`, so the outer pass misses it.
            // Fresh presence rechecks protect any ask still present.
            settleKnownConfirmTokensAbsentFromCurrentState();
          }
        } else if (liveQueue.length !== freshQueue.length) {
          safeSet(() => useFeedback.setState({ confirmQueue: liveQueue }));
          // Same verify for the prune-only publish: the post-state queue
          // must be exactly the live remainder, else the merge threw and
          // the settled/false heads are still queued — retry instead.
          const afterPrune = safeGetState();
          let pruned = false;
          if (afterPrune) {
            const queueAfterPrune = safeArraySnapshotDetailed(safeQueueOf(afterPrune)).items;
            pruned = queueAfterPrune.length === liveQueue.length
              && queueAfterPrune.every((entry, index) => entry === liveQueue[index]);
          }
          if (pruned) {
            promotionSettled = true;
            // Same merge-overwrite mop-up as the promotion publish above.
            settleKnownConfirmTokensAbsentFromCurrentState();
          }
        } else {
          promotionSettled = true;
        }
      }
      if (!promotionSettled) {
        // Retry exhaustion (the version kept moving under every attempt): still
        // promote from the latest state when the slot is free, so the queue
        // cannot strand behind the cleared head forever.
        try {
          // Post-snapshot recheck: capture the version BEFORE the snapshot
          // reads, then re-verify it (and that the slot is still free)
          // after building `finalLive` and BEFORE publishing — entry
          // getters read during the snapshot can reentrantly seed a live
          // prompt into the free slot, and publishing the stale queue
          // would overwrite it.
          const versionAtSnapshot = confirmStateVersion;
          const finalState = safeGetState() ?? state;
          if (!confirmSlotOccupiedIn(finalState)) {
            const finalQueueDetailed = safeArraySnapshotDetailed(safeQueueOf(finalState));
            if (!finalQueueDetailed.incomplete) {
              const finalQueue = finalQueueDetailed.items;
              const finalLive = liveQueueOf(finalQueue);
              // Slot-free re-read FIRST, version captured AFTER it: an ask
              // seeded during the free-slot read bumps the version, and
              // the recheck must catch it instead of pairing a stale
              // version verdict with the fresh slot read.
              const slotStillFree = !confirmSlotOccupiedIn(safeGetState() ?? state);
              const versionStable = confirmStateVersion === versionAtSnapshot;
              if (versionStable && slotStillFree) {
                if (finalLive.length > 0) {
                  safeSet(() => useFeedback.setState({ confirm: finalLive[0], confirmQueue: finalLive.slice(1) }));
                } else if (finalLive.length !== finalQueue.length) {
                  safeSet(() => useFeedback.setState({ confirmQueue: finalLive }));
                }
                // Merge-overwrite mop-up (see the verified promotion above).
                settleKnownConfirmTokensAbsentFromCurrentState();
              }
            }
          }
        } catch { /* the promotion fallback is best-effort */ }
      }
    }
    if (clearedWithoutPromotion) {
      // Same version-recheck discipline as the promotion above: snapshot/settle/
      // prune are recomputed from the then-current state when a reentrant ask
      // lands during the getter reads, and aborted entirely when that ask
      // already filled the slot (settling its queue `false` from this older
      // notification would resolve asks behind a live prompt unseen). The
      // version is rechecked after BUILDING the snapshots and again after
      // building the prune publish, before anything is settled/published.
      let flushSettled = false;
      for (let attempt = 0; attempt < 10 && !flushSettled; attempt += 1) {
        const versionAtCompute = confirmStateVersion;
        const freshState = safeGetState() ?? state;
        const freshVisibleOccupied = confirmSlotOccupiedIn(freshState);
        const freshQueue = safeArraySnapshotDetailed(safeQueueOf(freshState)).items;
        const freshSnaps = queueSnapshotsOf(freshQueue, true);
        if (confirmStateVersion !== versionAtCompute) {
          if (currentConfirmSlotOccupied()) flushSettled = true;
          continue;
        }
        if (freshVisibleOccupied) { flushSettled = true; break; }
        // Build the post-flush queue BEFORE settling anything: the
        // queue snapshot reads below run entry getters that can reentrantly
        // seed a live prompt (bumping the version), and settling first would
        // resolve those freshly-seeded asks `false` behind the live prompt
        // before the version recheck below could abort. The post-flush
        // remainder is simulated from the same snapshots: a live entry drops
        // out exactly when this flush's settle would settle its token (its
        // strict token, or — for a token-less snap — the id-registered token
        // `settleConfirmById` would resolve).
        // Build `remaining` from the SAME `freshSnaps` snapshot used for
        // settling below (with each snap's target token captured once,
        // strict token ?? id-registered — the non-strict token a second
        // read would derive). A second `queueSnapshotsOf` read re-reads
        // per-read-varying entry getters, which can disagree with the
        // settling snapshot and retain a just-settled foreign entry as a
        // phantom queue entry.
        const snapTargets = freshSnaps.map((snap) => snap.token ?? tokenByConfirmId.get(snap.id));
        const willSettle = new Set<object>();
        for (const target of snapTargets) {
          if (target && rawResolversByToken.has(target)) willSettle.add(target);
        }
        const remaining = freshSnaps
          .filter((snap, snapIndex) => {
            const target = snapTargets[snapIndex];
            return snap.shapeValid && !isConfirmTokenSettled(target)
              && !(target && willSettle.has(target));
          })
          .map((snap) => snap.entry);
        if (confirmStateVersion !== versionAtCompute) {
          if (currentConfirmSlotOccupied()) flushSettled = true;
          continue;
        }
        // Final version recheck passed (nothing seeded during the reads
        // above): now settle the flushed questions, then prune them below.
        for (const snap of freshSnaps) {
          try {
            if (snap.token) settleConfirmByToken(snap.token, false);
            else settleConfirmById(snap.id, false);
          } catch { /* per-entry isolation */ }
        }
        // Remove the just-settled questions from the queue instead of leaving resolved
        // entries behind for a later `ask`/`answer` promotion to resurrect as phantoms.
        // (The nested `set` re-runs this subscription with `prev.confirm` already null, so
        // `clearedWithoutPromotion` is false there and this cannot loop.)
        if (remaining.length !== freshQueue.length) {
          safeSet(() => useFeedback.setState({ confirmQueue: remaining }));
          // Mop-up: the prune merge can overwrite a reentrant ask that
          // landed DURING `Object.assign` — registered after this pass's
          // `knownAtSubscriptionStart`, so the outer pass misses it.
          // Fresh presence rechecks protect any ask still present.
          settleKnownConfirmTokensAbsentFromCurrentState();
        }
        flushSettled = true;
      }
      if (!flushSettled) {
        // Retry exhaustion: flush the latest queue when the slot is still free,
        // so its asks resolve `false` instead of hanging invisible forever.
        try {
          // Post-snapshot recheck (like the promotion fallback above):
          // capture the version BEFORE the snapshot reads, then re-verify
          // it (and that the slot is still free) after building the
          // settling snapshot and BEFORE settling/publishing — entry
          // getters read during the snapshot can reentrantly seed a live
          // prompt, and settling the stale queue `false` would resolve
          // asks behind that live prompt unseen.
          const versionAtSnapshot = confirmStateVersion;
          const finalState = safeGetState() ?? state;
          if (!confirmSlotOccupiedIn(finalState)) {
            const finalQueueDetailed = safeArraySnapshotDetailed(safeQueueOf(finalState));
            if (!finalQueueDetailed.incomplete) {
              const finalQueue = finalQueueDetailed.items;
              // One snapshot for settling AND the remaining queue (target per
              // snap captured once, strict token ?? id-registered): a second
              // read (`liveQueueOf`) re-reads per-read-varying getters, which
              // can disagree with the settling snapshot and retain a
              // just-settled foreign entry as a phantom.
              const finalSnaps = queueSnapshotsOf(finalQueue, true);
              const finalTargets = finalSnaps.map((snap) => snap.token ?? tokenByConfirmId.get(snap.id));
              const finalWillSettle = new Set<object>();
              for (const target of finalTargets) {
                if (target && rawResolversByToken.has(target)) finalWillSettle.add(target);
              }
              // Slot-free re-read FIRST, version captured AFTER it: an ask
              // seeded during the free-slot read bumps the version, and
              // the recheck must catch it instead of pairing a stale
              // version verdict with the fresh slot read.
              const slotStillFree = !confirmSlotOccupiedIn(safeGetState() ?? state);
              const versionStable = confirmStateVersion === versionAtSnapshot;
              if (versionStable && slotStillFree) {
                for (const snap of finalSnaps) {
                  try {
                    if (snap.token) settleConfirmByToken(snap.token, false);
                    else settleConfirmById(snap.id, false);
                  } catch { /* per-entry isolation */ }
                }
                const finalRemaining = finalSnaps
                  .filter((snap, snapIndex) => {
                    const target = finalTargets[snapIndex];
                    return snap.shapeValid && !isConfirmTokenSettled(target)
                      && !(target && finalWillSettle.has(target));
                  })
                  .map((snap) => snap.entry);
                if (finalRemaining.length !== finalQueue.length) {
                  safeSet(() => useFeedback.setState({ confirmQueue: finalRemaining }));
                }
                // Merge-overwrite mop-up (see the verified flush prune above).
                settleKnownConfirmTokensAbsentFromCurrentState();
              }
            }
          }
        } catch { /* the flush fallback is best-effort */ }
      }
    }
    // Prune settled tokens (and their id registrations) that are no longer
    // visible or queued so the maps stay bounded by the questions in flight —
    // EXCEPT tokens still present in `prev`: a subscriber that answers
    // synchronously during an `ask()` publish notification settles the token
    // and removes the entry in a nested set, whose notification would
    // otherwise prune the settled tombstone before `publishAskConfirm`'s
    // post-publish settled-check runs. That check would then miss the
    // settlement and republish the already-resolved prompt as a phantom
    // blocking the queue. Keeping the tombstone through the notification
    // that removed the entry (it prunes on the next one, where it is in
    // neither `prev` nor the present state) lets the publish cycle observe
    // the settlement first. That prev-or-present retention alone is NOT
    // enough when a later listener in the same outer notification makes an
    // intervening set (the token is then in neither): `publishAskConfirm`
    // pins the token until it finishes, and pinned tokens are retained here
    // regardless of prev/present until that pin releases.
    const prevTokens = new Set<object>();
    for (const snap of prevSnapshots) {
      const guardToken = snap.token ?? tokenForConfirmEntry(snap.entry, snap.id);
      if (guardToken) prevTokens.add(guardToken);
    }
    for (const settledToken of [...settledConfirmTokens]) {
      if (!presentTokens.has(settledToken) && !prevTokens.has(settledToken) && !pinnedConfirmTokens.has(settledToken)) settledConfirmTokens.delete(settledToken);
    }
    for (const [registeredId, registeredToken] of [...tokenByConfirmId]) {
      if (!presentTokens.has(registeredToken) && !prevTokens.has(registeredToken) && !pinnedConfirmTokens.has(registeredToken) && !rawResolversByToken.has(registeredToken)) {
        tokenByConfirmId.delete(registeredId);
      }
    }
  } catch { /* last resort: this subscription must never throw into a publisher */ }
});

/** Error text that can never throw: an Error with a throwing/non-string
 *  `message` getter, a null-prototype object (no `toString` — `String()`
 *  throws), or any value whose stringification throws all read as the fixed
 *  fallback instead of propagating into the toast path. */
const errorText = (err: unknown): string => {
  try {
    if (err instanceof Error) {
      try {
        const message: unknown = err.message;
        return typeof message === 'string' ? message : 'Unknown error';
      } catch { return 'Unknown error'; }
    }
  } catch { return 'Unknown error'; }
  try { return String(err); } catch { return 'Unknown error'; }
};

/** Thrown when the user declines a confirmation; callers' error toasts ignore it. */
export class CancelledError extends Error {
  constructor() {
    super('Cancelled');
    this.name = 'CancelledError';
  }
}

/** Guarded dispatch to the store's `push`: a throwing `getState()`, a
 *  throwing/missing/non-function `push` (externally seeded replacement), or
 *  a non-numeric result degrades to `0` (no toast landed) instead of
 *  throwing synchronously into event handlers/store actions. */
const safePushToast = (input: Omit<Toast, 'id' | 'tone'> & { tone?: ToastTone }): number => {
  try {
    const push: unknown = useFeedback.getState()?.push;
    if (typeof push !== 'function') return 0;
    const result: unknown = (push as FeedbackState['push'])(input);
    return typeof result === 'number' && Number.isFinite(result) ? result : 0;
  } catch { return 0; }
};

/** Prefix text that can never throw: template interpolation of a Symbol or
 *  an object with a throwing `toString`/`valueOf` would throw synchronously
 *  (String() handles Symbols; anything else that throws reads as no prefix). */
const safeToastPrefix = (prefix: unknown): string => {
  try { return String(prefix); } catch { return ''; }
};

/** Imperative helpers usable from event handlers and store actions. */
export const toast = {
  info: (message: string, undo?: Toast['undo']) => safePushToast({ message, tone: 'info', undo }),
  success: (message: string, undo?: Toast['undo']) => safePushToast({ message, tone: 'success', undo }),
  error: (err: unknown, prefix?: string): number | undefined => {
    // `instanceof` itself can throw (revoked proxy err): guard it so the
    // toast path never throws to its caller; a throwing check reads as
    // "not cancelled" and the error is still toasted via `errorText`.
    let cancelled = false;
    try { cancelled = err instanceof CancelledError; } catch { cancelled = false; }
    if (cancelled) return undefined;
    let message: string;
    try {
      const text = errorText(err);
      const prefixText = prefix ? safeToastPrefix(prefix) : '';
      message = prefixText ? `${prefixText}: ${text}` : text;
    } catch {
      try { message = errorText(err); } catch { message = 'Unknown error'; }
    }
    return safePushToast({ message, tone: 'error' });
  },
};

/** Ask before a destructive action. Resolves false when the user cancels.
 *  A throwing `getState()`, a throwing/missing/non-function `ask`, a
 *  non-promise result, or a rejecting ask degrades to `Promise<false>`
 *  instead of throwing synchronously into the caller. */
export const confirmAction = (title: string, confirmLabel: string, message?: string): Promise<boolean> => {
  try {
    const ask: unknown = useFeedback.getState()?.ask;
    if (typeof ask !== 'function') return Promise.resolve(false);
    const result: unknown = (ask as FeedbackState['ask'])({ title, confirmLabel, message });
    if (!result || typeof (result as { then?: unknown }).then !== 'function') return Promise.resolve(false);
    // Wrap in a native promise: a non-native thenable's `.then(...)` may return
    // undefined (or a non-promise), which would leak out of this Promise<boolean>
    // API — `await` would read it as cancel and `.then` callers would throw.
    // `Promise.resolve` assimilates the thenable into a real promise instead.
    return Promise.resolve(result as Promise<boolean>).then((ok) => ok === true, () => false);
  } catch { return Promise.resolve(false); }
};
