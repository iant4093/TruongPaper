// src/lib/writeQueue.ts
// Debounced, last-write-wins backend writes for slider-style controls. The UI updates its
// local state on every tick; only the newest write per key is sent, after a quiet period.
//
// Writes run one at a time (never concurrently in flight): a write that becomes due while
// another is running waits in a FIFO queue, and a rejection settles that write's waiters
// without wedging the queue. `flush()` starts due writes immediately; `drain(prefix)`
// resolves once the prefix's writes have settled, success or failure — the original
// `schedule()` promises still carry the outcome for their callers.

type Waiter = { resolve: () => void; reject: (error: unknown) => void };
interface Entry {
  key: string;
  timer?: ReturnType<typeof setTimeout>;
  write: () => Promise<unknown>;
  waiters: Waiter[];
  /** Sequence captured when this entry was scheduled, to spot superseded failures. */
  seq: number;
  /** Resolves when this entry settles (or is coalesced into a newer write); never rejects. */
  done: Promise<void>;
  settleDone: () => void;
}

export class WriteQueue {
  private pending = new Map<string, Entry>();
  private queued: Entry[] = [];
  private running: Entry | null = null;
  /** Bumped on every schedule(), so a slow older write cannot report a stale failure. */
  private sequence = new Map<string, number>();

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
      let settleDone!: () => void;
      const done = new Promise<void>((r) => { settleDone = r; });
      const entry: Entry = {
        key,
        write,
        waiters: [...waiters, { resolve, reject }],
        seq: this.sequence.get(key) as number,
        done,
        settleDone,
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

  /** Resolve when every write for `prefix` that is pending, queued or running has settled. */
  drain(prefix = ''): Promise<void> {
    const dones: Promise<void>[] = [];
    for (const [key, entry] of this.pending) {
      if (key.startsWith(prefix)) dones.push(entry.done);
    }
    if (this.running && this.running.key.startsWith(prefix)) dones.push(this.running.done);
    for (const entry of this.queued) {
      if (entry.key.startsWith(prefix)) dones.push(entry.done);
    }
    return Promise.all(dones).then(() => undefined);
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
    entry.settleDone();
    // Start the next queued write synchronously so flush() observes it immediately.
    const next = this.queued.shift();
    if (next) this.start(next);
  }
}

/** Shared by the store and the property inspector so both coalesce into the same slot. */
export const wallpaperWrites = new WriteQueue(150);
export const propertyWriteKey = (wallpaperId: string, propKey: string) => `prop:${wallpaperId}:${propKey}`;
export const adjustmentWriteKey = (wallpaperId: string) => `adj:${wallpaperId}`;
