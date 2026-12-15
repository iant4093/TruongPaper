// src/lib/writeQueue.ts
// Debounced, last-write-wins backend writes for slider-style controls. The UI updates its
// local state on every tick; only the newest write per key is sent, after a quiet period.
//
// Writes run one at a time (never concurrently in flight): a write that becomes due while
// another is running waits in a FIFO queue, and a rejection settles that write's waiters
// without wedging the queue. `flush()` starts due writes immediately; `drain(prefix)`
// resolves once the prefix's writes have settled, and rejects when the latest write for the
// prefix failed — the original `schedule()` promises still carry the outcome for their
// callers. Callers such as preset saving must not snapshot a value that never landed.

type Waiter = { resolve: () => void; reject: (error: unknown) => void };
interface Entry {
  key: string;
  timer?: ReturnType<typeof setTimeout>;
  write: () => Promise<unknown>;
  waiters: Waiter[];
  /** Sequence captured when this entry was scheduled, to spot superseded failures. */
  seq: number;
  /** Settles when this entry settles (or is coalesced into a newer write). Rejects only
   *  when this entry is the latest write for its key and it failed. */
  done: Promise<void>;
  settleDone: () => void;
  failDone: (error: unknown) => void;
}

export class WriteQueue {
  private pending = new Map<string, Entry>();
  private queued: Entry[] = [];
  private running: Entry | null = null;
  /** Bumped on every schedule(), so a slow older write cannot report a stale failure. */
  private sequence = new Map<string, number>();
  /** Latest settled failure per key with a global sequence stamp. `drain()` consults
   *  this at the end so a failure that settles (and leaves the live maps) between two
   *  collection iterations is still reported instead of resolving success. */
  private failureSeq = 0;
  private failuresByKey = new Map<string, { error: unknown; seq: number; writeSeq: number }>();
  /** Global schedule generation: bumped on every schedule() across all keys, so a
   *  snapshot taken at fetch start can later tell which keys were (re)written during
   *  the flight — including writes that started AND settled before the snapshot lands
   *  (and are therefore no longer pending at landing, but whose optimistic local value
   *  the pre-write snapshot must still not overwrite). */
  private scheduleGenerationCounter = 0;
  private lastScheduleSeqByKey = new Map<string, number>();

  constructor(private readonly delayMs = 150) {}

  /**
   * Replace any pending write for `key`. The promise settles when the final coalesced
   * write finishes; a failure of a write that has since been superseded resolves quietly.
   */
  schedule(key: string, write: () => Promise<unknown>): Promise<void> {
    return new Promise<void>((resolve, reject) => {
      const waiters: Waiter[] = [];
      const previous = this.pending.get(key);
      if (previous) {
        clearTimeout(previous.timer);
        waiters.push(...previous.waiters);
        previous.settleDone();
        this.pending.delete(key);
      }
      // A due-but-not-yet-started write for the same key coalesces into this one too.
      const queuedAt = this.queued.findIndex((entry) => entry.key === key);
      if (queuedAt >= 0) {
        const [queued] = this.queued.splice(queuedAt, 1);
        waiters.push(...queued.waiters);
        queued.settleDone();
      }
      this.sequence.set(key, (this.sequence.get(key) ?? 0) + 1);
      this.lastScheduleSeqByKey.set(key, ++this.scheduleGenerationCounter);
      let settleDone!: () => void;
      let failDone!: (error: unknown) => void;
      const done = new Promise<void>((resolvePromise, rejectPromise) => {
        settleDone = resolvePromise;
        failDone = rejectPromise;
      });
      // A failed write nobody drains must not surface as an unhandled rejection; drain()
      // attaches its own handler and still observes the failure.
      done.catch(() => {});
      const entry: Entry = {
        key,
        write,
        waiters: [...waiters, { resolve, reject }],
        seq: this.sequence.get(key) as number,
        done,
        settleDone,
        failDone,
      };
      entry.timer = setTimeout(() => this.run(key), this.delayMs);
      this.pending.set(key, entry);
    });
  }

  /**
   * Send every pending write whose key starts with `prefix` now (all of them when omitted).
   * Fire-and-forget by design (it is used as an effect cleanup, so it must return void);
   * callers that must wait for the writes to land follow with `await this.drain(prefix)`.
   */
  flush(prefix = ''): void {
    for (const key of [...this.pending.keys()]) {
      if (key.startsWith(prefix)) this.run(key);
    }
  }

  /**
   * Resolve when every write for `prefix` that is pending, queued or running has settled,
   * including writes scheduled (coalescing over an in-flight one) while this drain was
   * already waiting. Rejects when the latest write for the prefix failed, so callers do
   * not snapshot a value that never landed.
   */
  async drain(prefix = ''): Promise<void> {
    // Failures collected across every iteration: a write flushed and failed while an
    // earlier batch was being awaited can settle (and leave the maps) before the next
    // collection runs, so re-collecting alone would miss it and resolve success.
    const startFailureSeq = this.failureSeq;
    for (;;) {
      const dones: Promise<void>[] = [];
      for (const [key, entry] of this.pending) {
        if (key.startsWith(prefix)) dones.push(entry.done);
      }
      if (this.running && this.running.key.startsWith(prefix)) dones.push(this.running.done);
      for (const entry of this.queued) {
        if (entry.key.startsWith(prefix)) dones.push(entry.done);
      }
      if (dones.length === 0) break;
      await Promise.allSettled(dones);
      // A write scheduled while awaiting (often coalescing over one just awaited) is not
      // in `dones`; loop and wait for it too instead of resolving early.
    }
    // Include failures that settled during this drain but were never collected above.
    // A failure superseded by a later successful write for the same key has been cleared
    // from the map (and a still-superseded entry is ignored by write sequence), so a
    // collected `done` rejection alone must not fail a drain whose latest write landed.
    const recorded = [...this.failuresByKey.entries()]
      .filter(([key, failure]) => key.startsWith(prefix) && failure.seq > startFailureSeq
        && this.sequence.get(key) === failure.writeSeq)
      .sort((a, b) => a[1].seq - b[1].seq);
    if (recorded.length > 0) throw recorded[0][1].error;
  }

  /** Keys of writes for `prefix` that are debouncing, queued, or actually in flight. */
  pendingKeys(prefix = ''): string[] {
    const keys = new Set<string>();
    if (this.running && this.running.key.startsWith(prefix)) keys.add(this.running.key);
    for (const entry of this.queued) {
      if (entry.key.startsWith(prefix)) keys.add(entry.key);
    }
    for (const key of this.pending.keys()) {
      if (key.startsWith(prefix)) keys.add(key);
    }
    return [...keys];
  }

  /** Current global schedule generation (see `keysScheduledSince`). */
  scheduleGeneration(): number {
    return this.scheduleGenerationCounter;
  }

  /** Keys under `prefix` whose latest write was scheduled after `sinceSeq` — including
   *  writes that have already settled again (successfully or not). This is the write-start
   *  counterpart to `pendingKeys`: a snapshot read before such a write started cannot
   *  contain its value, however long ago it settled. */
  keysScheduledSince(prefix: string, sinceSeq: number): string[] {
    const keys: string[] = [];
    for (const [key, seq] of this.lastScheduleSeqByKey) {
      if (seq > sinceSeq && key.startsWith(prefix)) keys.push(key);
    }
    return keys;
  }

  /** True when `key`'s latest write was scheduled after `sinceSeq` (see above). */
  scheduledSince(key: string, sinceSeq: number): boolean {
    // Also accept the separator-terminated form of the key: manual exact-key
    // lookups built without the trailing separator (legacy callers) must
    // still see a write scheduled under `propertyWriteKey`'s terminated key.
    return Math.max(
      this.lastScheduleSeqByKey.get(key) ?? 0,
      this.lastScheduleSeqByKey.get(`${key}:`) ?? 0,
    ) > sinceSeq;
  }

  /** Current failure generation: bumped on every latest-write failure. */
  failureGeneration(): number {
    return this.failureSeq;
  }

  /** Earliest recorded latest-write failure for `prefix` with seq after `sinceSeq`. */
  firstFailureSince(prefix: string, sinceSeq: number): { error: unknown; seq: number } | undefined {
    let first: { error: unknown; seq: number } | undefined;
    for (const [key, failure] of this.failuresByKey) {
      // Ignore failures superseded by a newer write for the key (their entry is cleared
      // once that write succeeds; while it is still pending this keeps them invisible).
      if (key.startsWith(prefix) && failure.seq > sinceSeq && this.sequence.get(key) === failure.writeSeq
        && (!first || failure.seq < first.seq)) {
        first = failure;
      }
    }
    return first;
  }

  /** True while a write for `prefix` is debouncing, queued, or actually in flight. */
  hasPending(prefix = ''): boolean {
    if (this.running && this.running.key.startsWith(prefix)) return true;
    if (this.queued.some((entry) => entry.key.startsWith(prefix))) return true;
    return [...this.pending.keys()].some((key) => key.startsWith(prefix));
  }

  private run(key: string): void {
    const entry = this.pending.get(key);
    if (!entry) return;
    clearTimeout(entry.timer);
    this.pending.delete(key);
    if (this.running) {
      this.queued.push(entry);
      return;
    }
    this.start(entry);
  }

  private start(entry: Entry): void {
    this.running = entry;
    let result: Promise<unknown>;
    try {
      result = Promise.resolve(entry.write());
    } catch (error) {
      result = Promise.reject(error);
    }
    result.then(
      () => this.finish(entry, undefined, false),
      (error) => this.finish(entry, error, true),
    );
  }

  private finish(entry: Entry, error: unknown, failed: boolean): void {
    if (this.running === entry) this.running = null;
    const superseded = this.sequence.get(entry.key) !== entry.seq;
    entry.waiters.forEach((w) => (!failed || superseded ? w.resolve() : w.reject(error)));
    // Only the latest write's failure rejects `done` (and therefore drain()); a failure
    // superseded by a newer write resolves quietly, mirroring the waiters above.
    if (failed && !superseded) {
      entry.failDone(error);
      this.failureSeq += 1;
      this.failuresByKey.set(entry.key, { error, seq: this.failureSeq, writeSeq: entry.seq });
    } else {
      // A later success for the same key supersedes an earlier recorded failure.
      if (!failed) this.failuresByKey.delete(entry.key);
      entry.settleDone();
    }
    // Start the next queued write synchronously so flush() observes it immediately.
    const next = this.queued.shift();
    if (next) this.start(next);
  }
}

/** Shared by the store and the property inspector so both coalesce into the same slot.
 *  Trailing separator (like `adj:` below): a full key used as a `flush(prefix)` /
 *  `pendingKeys(prefix)` prefix can then match only its OWN write, never a sibling
 *  property whose key merely starts with this one (`rain` vs `rainIntensity`).
 *  Prefix callers audit: `flush('prop:<id>:')` / `drain('prop:<id>:')` still match
 *  every property write for the wallpaper; exact-key `flush(propertyWriteKey(...))`
 *  matches only that property. Consumers slicing a key back to its property name
 *  must strip the trailing separator. */
export const wallpaperWrites = new WriteQueue(150);
export const propertyWriteKey = (wallpaperId: string, propKey: string) => `prop:${wallpaperId}:${propKey}:`;
// Trailing separator so prefix matching cannot confuse `adj:workshop:123:` with
// `adj:workshop:1234:` (property keys already carry the same separator).
export const adjustmentWriteKey = (wallpaperId: string) => `adj:${wallpaperId}:`;
/** Separator-terminated like `adj:` so `DISPLAY-1` cannot prefix-match `DISPLAY-12`. */
export const monitorVolumeWriteKey = (monitorId: string) => `monitor-volume:${monitorId}:`;
