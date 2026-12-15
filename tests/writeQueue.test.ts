// tests/writeQueue.test.ts — WriteQueue drain/coalesce/failure legs
// (round-42 #96). Node env: flush() drives writes synchronously past the
// debounce timer, gated promises control settle order deterministically.
import { describe, expect, it, vi } from 'vitest';
import {
  WriteQueue,
  adjustmentWriteKey,
  monitorVolumeWriteKey,
  propertyWriteKey,
} from '../src/lib/writeQueue';

describe('round-42 #96 WriteQueue', () => {
  it('drain-failure: a latest-write failure settling during drain rejects drain with that error (and the schedule promise rejects too)', async () => {
    const q = new WriteQueue(60_000);
    let rejectWrite!: (e: unknown) => void;
    const gate = new Promise<unknown>((_resolve, reject) => { rejectWrite = reject; });
    const write = vi.fn(() => gate);
    const scheduled = q.schedule('prop:w:rain', write);
    const scheduledOutcome = scheduled.then(() => 'resolved', (e: unknown) => e);
    q.flush('prop:');
    expect(write).toHaveBeenCalledTimes(1);
    // Drain waits on the running write; its failure must reject drain.
    const draining = q.drain('prop:');
    const drainOutcome = draining.then(() => 'resolved', (e: unknown) => e);
    const failure = new Error('write exploded42');
    rejectWrite(failure);
    await expect(scheduledOutcome).resolves.toBe(failure);
    await expect(drainOutcome).resolves.toBe(failure);
    expect(q.hasPending('prop:')).toBe(false);
    // The queue is not wedged: a later write for the same key runs and a
    // fresh drain resolves (the recorded failure was superseded).
    const ok = vi.fn(async () => 'fine');
    const second = q.schedule('prop:w:rain', ok);
    q.flush('prop:');
    await expect(second).resolves.toBeUndefined();
    await expect(q.drain('prop:')).resolves.toBeUndefined();
  });

  it('settle-during-drain: a write scheduled while drain waits is also awaited (drain does not resolve early)', async () => {
    const q = new WriteQueue(60_000);
    let releaseA!: () => void;
    const gateA = new Promise<void>((resolve) => { releaseA = resolve; });
    let releaseB!: () => void;
    const gateB = new Promise<void>((resolve) => { releaseB = resolve; });
    const writeA = vi.fn(async () => { await gateA; });
    const writeB = vi.fn(async () => { await gateB; });
    const first = q.schedule('prop:w:a', writeA);
    q.flush('prop:');
    expect(writeA).toHaveBeenCalledTimes(1);
    let drainSettled: string | null = null;
    const draining = q.drain('prop:').then(() => { drainSettled = 'resolved'; }, () => { drainSettled = 'rejected'; });
    // Schedule B DURING the drain wait (different key, same prefix).
    // Writes serialize: B is due (flushed) but queued behind running A.
    const second = q.schedule('prop:w:b', writeB);
    q.flush('prop:w:b');
    expect(writeB).toHaveBeenCalledTimes(0);
    await actTick();
    expect(drainSettled).toBeNull(); // still waiting on A (and B queued behind it)
    releaseA();
    await first;
    await actTick();
    // A settled; B has now STARTED (still gated): drain must NOT have
    // resolved early — it re-collects and waits for B too.
    expect(writeB).toHaveBeenCalledTimes(1);
    expect(drainSettled).toBeNull();
    releaseB();
    await second;
    await draining;
    expect(drainSettled).toBe('resolved');
  });

  it('queued-coalesce: a second schedule for a key whose write is queued behind a running write coalesces into one run (first fn never called, both promises settle with it)', async () => {
    const q = new WriteQueue(60_000);
    let releaseFirst!: () => void;
    const gateFirst = new Promise<void>((resolve) => { releaseFirst = resolve; });
    const firstWrite = vi.fn(async () => { await gateFirst; });
    q.schedule('prop:w:first', firstWrite);
    q.flush('prop:'); // first is now RUNNING
    expect(firstWrite).toHaveBeenCalledTimes(1);
    const supersededWrite = vi.fn(async () => 'superseded');
    const freshWrite = vi.fn(async () => 'fresh');
    const pSuperseded = q.schedule('prop:w:second', supersededWrite);
    q.flush('prop:w:second'); // due now, but queued behind the running write
    expect(supersededWrite).not.toHaveBeenCalled();
    expect(q.pendingKeys('prop:')).toEqual(expect.arrayContaining(['prop:w:first', 'prop:w:second']));
    // Coalesce over the QUEUED entry, then flush the fresh write due
    // (it queues behind the still-running first write).
    const pFresh = q.schedule('prop:w:second', freshWrite);
    q.flush('prop:w:second');
    let supersededSettled = false;
    void pSuperseded.then(() => { supersededSettled = true; });
    releaseFirst();
    await pFresh;
    await pSuperseded;
    expect(supersededSettled).toBe(true); // settled quietly with the coalesced write
    expect(supersededWrite).not.toHaveBeenCalled();
    expect(freshWrite).toHaveBeenCalledTimes(1);
    await expect(q.drain('prop:')).resolves.toBeUndefined();
  });

  it('sync-throw: a write that throws synchronously rejects its schedule promise, does not wedge the queue, and fails drain', async () => {
    const q = new WriteQueue(60_000);
    const boom = new Error('sync write boom42');
    const throwing = vi.fn((): Promise<unknown> => { throw boom; });
    const scheduled = q.schedule('prop:w:boom', throwing);
    const outcome = scheduled.then(() => 'resolved', (e: unknown) => e);
    expect(() => q.flush('prop:')).not.toThrow(); // flush itself never throws
    await expect(outcome).resolves.toBe(boom);
    expect(throwing).toHaveBeenCalledTimes(1);
    // Queue continues: the next key's write still runs to completion.
    const ok = vi.fn(async () => 'fine');
    const second = q.schedule('prop:w:ok', ok);
    q.flush('prop:w:ok');
    await expect(second).resolves.toBeUndefined();
    expect(ok).toHaveBeenCalledTimes(1);
    // And a drain started before a sync-throwing write settles rejects.
    const q2 = new WriteQueue(60_000);
    const s2 = q2.schedule('prop:x:boom', throwing);
    const s2Outcome = s2.then(() => 'resolved', (e: unknown) => e);
    const draining2 = q2.drain('prop:');
    const drainOutcome2 = draining2.then(() => 'resolved', (e: unknown) => e);
    q2.flush('prop:');
    await expect(s2Outcome).resolves.toBe(boom);
    await expect(drainOutcome2).resolves.toBe(boom);
  });
});

describe('round-43 #96 WriteQueue second-prefix isolation', () => {
  it('flush/drain/hasPending/failure are prefix-scoped: a gated adj: write neither blocks drain(prop:) nor leaks its failure into it', async () => {
    const q = new WriteQueue(60_000);
    let releaseProp!: () => void;
    const propGate = new Promise<void>((resolve) => { releaseProp = resolve; });
    const propWrite = vi.fn(async () => { await propGate; });
    const adjBoom = new Error('adj write exploded43');
    let rejectAdj!: (e: unknown) => void;
    const adjGate = new Promise<unknown>((_resolve, reject) => { rejectAdj = reject; });
    const adjWrite = vi.fn(() => adjGate);
    const propDone = q.schedule('prop:w:rain', propWrite);
    const adjDone = q.schedule('adj:w:zoom', adjWrite);
    const adjOutcome = adjDone.then(() => 'resolved', (e: unknown) => e);
    // flush(prop:) starts ONLY the prop write.
    q.flush('prop:');
    expect(propWrite).toHaveBeenCalledTimes(1);
    expect(adjWrite).not.toHaveBeenCalled();
    expect(q.pendingKeys('prop:')).toEqual(['prop:w:rain']);
    expect(q.pendingKeys('adj:')).toEqual(['adj:w:zoom']);
    expect(q.hasPending('adj:')).toBe(true);
    releaseProp();
    await expect(propDone).resolves.toBeUndefined();
    // drain(prop:) resolves while adj: is STILL pending (debouncing).
    await expect(q.drain('prop:')).resolves.toBeUndefined();
    expect(q.hasPending('adj:')).toBe(true);
    // Now run and fail the adj write.
    q.flush('adj:');
    expect(adjWrite).toHaveBeenCalledTimes(1);
    const adjDrain = q.drain('adj:');
    const adjDrainOutcome = adjDrain.then(() => 'resolved', (e: unknown) => e);
    rejectAdj(adjBoom);
    await expect(adjOutcome).resolves.toBe(adjBoom);
    await expect(adjDrainOutcome).resolves.toBe(adjBoom);
    // The adj failure does NOT leak into the prop prefix…
    await expect(q.drain('prop:')).resolves.toBeUndefined();
    expect(q.firstFailureSince('prop:', 0)).toBeUndefined();
    expect(q.firstFailureSince('adj:', 0)?.error).toBe(adjBoom);
    // …and keysScheduledSince is prefix-scoped too.
    expect(q.keysScheduledSince('prop:', 0)).toEqual(['prop:w:rain']);
    expect(q.keysScheduledSince('adj:', 0)).toEqual(['adj:w:zoom']);
  });

  it('round-45 #96: seq-boundary STRICT — scheduledSince/keysScheduledSince use > (at-boundary excluded, boundary+1 included), settled writes retained', async () => {
    const q = new WriteQueue(60_000);
    const gen0 = q.scheduleGeneration();
    expect(gen0).toBe(0);
    const writeA = vi.fn(async () => {});
    const doneA = q.schedule('prop:w:a', writeA);
    const gen1 = q.scheduleGeneration();
    expect(gen1).toBe(1);
    const writeB = vi.fn(async () => {});
    const doneB = q.schedule('prop:w:b', writeB);
    const gen2 = q.scheduleGeneration();
    expect(gen2).toBe(2);
    // scheduledSince: strictly after the boundary seq.
    expect(q.scheduledSince('prop:w:a', gen0)).toBe(true);
    expect(q.scheduledSince('prop:w:a', gen1)).toBe(false); // AT boundary: excluded (>= mutant fails)
    expect(q.scheduledSince('prop:w:b', gen1)).toBe(true);
    expect(q.scheduledSince('prop:w:b', gen2)).toBe(false);
    expect(q.scheduledSince('prop:w:unknown', gen0)).toBe(false);
    expect(q.scheduledSince('prop:w:unknown', gen2)).toBe(false);
    // keysScheduledSince: same strict boundary, prefix-scoped.
    expect(q.keysScheduledSince('prop:', gen1)).toEqual(['prop:w:b']);
    expect(q.keysScheduledSince('prop:', gen2)).toEqual([]);
    expect([...q.keysScheduledSince('prop:', gen0)].sort()).toEqual(['prop:w:a', 'prop:w:b']);
    expect(q.keysScheduledSince('adj:', gen0)).toEqual([]);
    // Settled writes are RETAINED in the schedule record (the write-start
    // counterpart), however long ago they settled.
    q.flush('prop:');
    await expect(doneA).resolves.toBeUndefined();
    await expect(doneB).resolves.toBeUndefined();
    expect(q.hasPending('prop:')).toBe(false);
    expect(q.scheduledSince('prop:w:a', gen0)).toBe(true);
    expect(q.scheduledSince('prop:w:a', gen1)).toBe(false);
    expect(q.keysScheduledSince('prop:', gen1)).toEqual(['prop:w:b']);
  });

  it('a failure settling during drain(adj:) while drain(prop:) waits does not reject the prop drain', async () => {
    const q = new WriteQueue(60_000);
    let releaseProp!: () => void;
    const propGate = new Promise<void>((resolve) => { releaseProp = resolve; });
    const propWrite = vi.fn(async () => { await propGate; });
    const adjBoom = new Error('mid-drain adj boom43');
    let rejectAdj!: (e: unknown) => void;
    const adjGate = new Promise<unknown>((_resolve, reject) => { rejectAdj = reject; });
    const adjWrite = vi.fn(() => adjGate);
    const propDone = q.schedule('prop:w:a', propWrite);
    const adjDone = q.schedule('adj:w:b', adjWrite);
    const adjOutcome = adjDone.then(() => 'resolved', (e: unknown) => e);
    q.flush(''); // FIFO: prop runs, adj queues behind it
    expect(propWrite).toHaveBeenCalledTimes(1);
    expect(adjWrite).not.toHaveBeenCalled();
    const propDrain = q.drain('prop:');
    const adjDrain = q.drain('adj:');
    const adjDrainOutcome = adjDrain.then(() => 'resolved', (e: unknown) => e);
    releaseProp();
    await actTick();
    // adj now runs (queued behind prop) and fails DURING both drains.
    expect(adjWrite).toHaveBeenCalledTimes(1);
    rejectAdj(adjBoom);
    await expect(adjOutcome).resolves.toBe(adjBoom);
    await expect(adjDrainOutcome).resolves.toBe(adjBoom);
    await expect(propDone).resolves.toBeUndefined();
    await expect(propDrain).resolves.toBeUndefined();
  });
});

describe('round-44 #96 WriteQueue sibling-prefix boundary + key constructors', () => {
  it('key constructors are separator-terminated: adj:…123: cannot prefix-match …1234:, monitor-volume DISPLAY-1 cannot prefix-match DISPLAY-12', () => {
    expect(propertyWriteKey('workshop:1', 'rain_speed')).toBe('prop:workshop:1:rain_speed:');
    expect(propertyWriteKey('workshop:1', 'rain_speed').startsWith(propertyWriteKey('workshop:1', 'rain'))).toBe(false);
    expect(adjustmentWriteKey('workshop:123')).toBe('adj:workshop:123:');
    expect(adjustmentWriteKey('workshop:1234').startsWith(adjustmentWriteKey('workshop:123'))).toBe(false);
    expect(monitorVolumeWriteKey('DISPLAY-1')).toBe('monitor-volume:DISPLAY-1:');
    expect(monitorVolumeWriteKey('DISPLAY-12').startsWith(monitorVolumeWriteKey('DISPLAY-1'))).toBe(false);
    // And the exact key still prefix-matches itself + its own prop keys.
    expect(adjustmentWriteKey('workshop:123').startsWith(adjustmentWriteKey('workshop:123'))).toBe(true);
    expect(monitorVolumeWriteKey('DISPLAY-1').startsWith(monitorVolumeWriteKey('DISPLAY-1'))).toBe(true);
  });

  it('sibling boundary behavioral: flush/drain/hasPending/pendingKeys/failure are scoped to adj:workshop:123: — the …1234: sibling neither starts, blocks, nor leaks its failure', async () => {
    const q = new WriteQueue(60_000);
    const siblingBoom = new Error('sibling 1234 exploded44');
    let rejectSibling!: (e: unknown) => void;
    const siblingGate = new Promise<unknown>((_resolve, reject) => { rejectSibling = reject; });
    const siblingWrite = vi.fn(() => siblingGate);
    const ownWrite = vi.fn(async () => 'fine');
    const siblingDone = q.schedule(adjustmentWriteKey('workshop:1234'), siblingWrite);
    const siblingOutcome = siblingDone.then(() => 'resolved', (e: unknown) => e);
    const ownDone = q.schedule(adjustmentWriteKey('workshop:123'), ownWrite);
    // flush(scoped prefix) starts ONLY the 123 write.
    q.flush(adjustmentWriteKey('workshop:123'));
    expect(ownWrite).toHaveBeenCalledTimes(1);
    expect(siblingWrite).not.toHaveBeenCalled();
    expect(q.pendingKeys(adjustmentWriteKey('workshop:123'))).toEqual(['adj:workshop:123:']);
    expect(q.hasPending(adjustmentWriteKey('workshop:1234'))).toBe(true);
    await expect(ownDone).resolves.toBeUndefined();
    // drain(scoped) resolves while the sibling still debounces.
    await expect(q.drain(adjustmentWriteKey('workshop:123'))).resolves.toBeUndefined();
    expect(q.hasPending(adjustmentWriteKey('workshop:123'))).toBe(false);
    // Fail the sibling: its failure must not leak into the 123 prefix.
    q.flush(adjustmentWriteKey('workshop:1234'));
    expect(siblingWrite).toHaveBeenCalledTimes(1);
    rejectSibling(siblingBoom);
    await expect(siblingOutcome).resolves.toBe(siblingBoom);
    await expect(q.drain(adjustmentWriteKey('workshop:123'))).resolves.toBeUndefined();
    expect(q.firstFailureSince(adjustmentWriteKey('workshop:123'), 0)).toBeUndefined();
    expect(q.firstFailureSince(adjustmentWriteKey('workshop:1234'), 0)?.error).toBe(siblingBoom);
    expect(q.keysScheduledSince(adjustmentWriteKey('workshop:123'), 0)).toEqual(['adj:workshop:123:']);
  });

  it('monitor-volume sibling boundary: DISPLAY-1 drains/resolves while DISPLAY-12 is still pending', async () => {
    const q = new WriteQueue(60_000);
    let release12!: () => void;
    const gate12 = new Promise<void>((resolve) => { release12 = resolve; });
    const write12 = vi.fn(async () => { await gate12; });
    const write1 = vi.fn(async () => 'fine');
    const done12 = q.schedule(monitorVolumeWriteKey('DISPLAY-12'), write12);
    const done1 = q.schedule(monitorVolumeWriteKey('DISPLAY-1'), write1);
    q.flush(monitorVolumeWriteKey('DISPLAY-1'));
    expect(write1).toHaveBeenCalledTimes(1);
    expect(write12).not.toHaveBeenCalled();
    await expect(done1).resolves.toBeUndefined();
    await expect(q.drain(monitorVolumeWriteKey('DISPLAY-1'))).resolves.toBeUndefined();
    expect(q.hasPending(monitorVolumeWriteKey('DISPLAY-1'))).toBe(false);
    expect(q.hasPending(monitorVolumeWriteKey('DISPLAY-12'))).toBe(true);
    expect(q.pendingKeys(monitorVolumeWriteKey('DISPLAY-1'))).toEqual([]);
    // Cleanup: flush the sibling and let it land.
    q.flush(monitorVolumeWriteKey('DISPLAY-12'));
    release12();
    await done12;
  });

  it('round-46 #96: reschedule SAME KEY while PENDING — the coalesced reschedule bumps the schedule generation again (scheduledSince/keysScheduledSince see the LATEST seq, key listed once), only the newest write runs', async () => {
    const q = new WriteQueue(60_000);
    const gen0 = q.scheduleGeneration();
    const write1 = vi.fn(async () => {});
    const done1 = q.schedule('prop:w:resched', write1);
    const gen1 = q.scheduleGeneration();
    expect(gen1).toBe(gen0 + 1);
    // Reschedule the SAME key before the first write ever ran (pending
    // coalesce): generation bumps AGAIN and the key's latest seq moves.
    const write2 = vi.fn(async () => {});
    const done2 = q.schedule('prop:w:resched', write2);
    const gen2 = q.scheduleGeneration();
    expect(gen2).toBe(gen1 + 1);
    expect(q.scheduledSince('prop:w:resched', gen1)).toBe(true); // latest seq is past gen1
    expect(q.scheduledSince('prop:w:resched', gen2)).toBe(false);
    expect(q.keysScheduledSince('prop:', gen1)).toEqual(['prop:w:resched']); // once, not twice
    expect(q.keysScheduledSince('prop:', gen0)).toEqual(['prop:w:resched']);
    q.flush('prop:');
    await expect(done1).resolves.toBeUndefined(); // coalesced waiter settles with the newest write
    await expect(done2).resolves.toBeUndefined();
    expect(write1).not.toHaveBeenCalled();
    expect(write2).toHaveBeenCalledTimes(1);
    // The schedule record survives settlement (write-start counterpart).
    expect(q.scheduledSince('prop:w:resched', gen1)).toBe(true);
  });

  it('round-46 #96: reschedule SAME KEY while RUNNING — the in-flight write’s later failure is SUPERSEDED (waiters resolve, no failure recorded, drain resolves once the rescheduled write lands)', async () => {
    const q = new WriteQueue(60_000);
    let rejectFirst!: (e: unknown) => void;
    const firstGate = new Promise<unknown>((_resolve, reject) => { rejectFirst = reject; });
    const write1 = vi.fn(() => firstGate);
    const done1 = q.schedule('prop:w:running', write1);
    const done1Outcome = done1.then(() => 'resolved', (e: unknown) => e);
    q.flush('prop:'); // write1 starts + runs (gated)
    expect(write1).toHaveBeenCalledTimes(1);
    const genAfterFirst = q.scheduleGeneration();
    // Reschedule while RUNNING: a fresh pending entry with the next seq.
    const write2 = vi.fn(async () => {});
    const done2 = q.schedule('prop:w:running', write2);
    expect(q.scheduleGeneration()).toBe(genAfterFirst + 1);
    expect(q.scheduledSince('prop:w:running', genAfterFirst)).toBe(true);
    // The running write now FAILS — superseded by the reschedule, so its
    // waiter resolves quietly and NO failure is recorded for drain.
    rejectFirst(new Error('superseded in-flight failure46'));
    await expect(done1Outcome).resolves.toBe('resolved');
    expect(q.failureGeneration()).toBe(0);
    expect(q.firstFailureSince('prop:', 0)).toBeUndefined();
    // The rescheduled write lands; drain resolves (not the stale failure).
    q.flush('prop:');
    await expect(done2).resolves.toBeUndefined();
    expect(write2).toHaveBeenCalledTimes(1);
    await expect(q.drain('prop:')).resolves.toBeUndefined();
    expect(q.failureGeneration()).toBe(0);
  });

  it('round-46 #96: reschedule after a RECORDED failure — a later success on the same key clears the failure record (firstFailureSince goes undefined) without rewinding the failure generation', async () => {
    const q = new WriteQueue(60_000);
    const boom = new Error('first write failed46');
    const done1 = q.schedule('prop:w:retry', vi.fn(async () => { throw boom; }));
    const done1Outcome = done1.then(() => 'resolved', (e: unknown) => e);
    // Drain STARTS before the failure settles (a drain begun after the
    // failure recorded only sees failures newer than its start seq).
    const drainOutcome = q.drain('prop:').then(() => 'resolved', (e: unknown) => e);
    q.flush('prop:');
    await expect(done1Outcome).resolves.toBe(boom); // latest write failed: waiter rejects
    await expect(drainOutcome).resolves.toBe(boom);
    expect(q.failureGeneration()).toBe(1);
    expect(q.firstFailureSince('prop:', 0)).toEqual({ error: boom, seq: 1, writeSeq: 1 });
    // Reschedule the same key and succeed: the recorded failure is
    // superseded/cleared, drain resolves again, generation stays monotonic.
    const done2 = q.schedule('prop:w:retry', vi.fn(async () => {}));
    q.flush('prop:');
    await expect(done2).resolves.toBeUndefined();
    await expect(q.drain('prop:')).resolves.toBeUndefined();
    expect(q.firstFailureSince('prop:', 0)).toBeUndefined();
    expect(q.failureGeneration()).toBe(1);
  });

  it('round-47 #96: firstFailureSince STRICT boundary — since == failure.seq EXCLUDES that failure (seq > sinceSeq, never >=); since = seq-1 includes it as the first', async () => {
    const q = new WriteQueue(60_000);
    const boomA = new Error('failure A47');
    const boomB = new Error('failure B47');
    let rejectA!: (e: unknown) => void;
    let rejectB!: (e: unknown) => void;
    const gateA = new Promise<never>((_resolve, reject) => { rejectA = reject; });
    const gateB = new Promise<never>((_resolve, reject) => { rejectB = reject; });
    const doneA = q.schedule('prop:w:a47', vi.fn(() => gateA));
    const outcomeA = doneA.then(() => 'resolved', (e: unknown) => e);
    const doneB = q.schedule('prop:w:b47', vi.fn(() => gateB));
    const outcomeB = doneB.then(() => 'resolved', (e: unknown) => e);
    q.flush('prop:');
    await actTick(); // A running (FIFO), B queued
    rejectA(boomA);
    await expect(outcomeA).resolves.toBe(boomA); // failure seq 1
    await actTick(); // B now running
    rejectB(boomB);
    await expect(outcomeB).resolves.toBe(boomB); // failure seq 2
    expect(q.failureGeneration()).toBe(2);
    const first = q.firstFailureSince('prop:', 0);
    expect(first?.error).toBe(boomA);
    expect(first?.seq).toBe(1);
    // since == 1 (A's failure seq): A is EXCLUDED (strict >), B is first.
    // A >= mutant returns A's failure here.
    const afterFirst = q.firstFailureSince('prop:', 1);
    expect(afterFirst?.error).toBe(boomB);
    expect(afterFirst?.seq).toBe(2);
    // since == 2 (B's failure seq): both excluded.
    expect(q.firstFailureSince('prop:', 2)).toBeUndefined();
    // Prefix scoping still applies at the boundary.
    expect(q.firstFailureSince('adj:', 0)).toBeUndefined();
    expect(q.firstFailureSince('prop:w:a47', 0)?.error).toBe(boomA);
    expect(q.firstFailureSince('prop:w:a47', 1)).toBeUndefined();
  });

  it('round-48 #96: drain strict-> boundary — a failure recorded BEFORE drain starts (seq == startFailureSeq) does not poison the drain; a failure settling DURING the drain (seq > start) still rejects it with THAT error', async () => {
    const q = new WriteQueue(60_000);
    // Failure 1 settles with NO drain running (recorded seq 1).
    const boomBefore = new Error('pre-drain boom48');
    const first = q.schedule('prop:w:before', () => Promise.reject(boomBefore));
    const firstOutcome = first.then(() => 'resolved', (e: unknown) => e);
    q.flush('prop:');
    await expect(firstOutcome).resolves.toBe(boomBefore);
    expect(q.failureGeneration()).toBe(1);
    expect(q.hasPending('prop:')).toBe(false);
    // Boundary: fresh drain with nothing pending — the recorded
    // failure's seq EQUALS the drain's startFailureSeq (1), and the
    // strict `>` filter excludes it. A `>=` mutant rejects here.
    await expect(q.drain('prop:')).resolves.toBeUndefined();
    // Twin: a failure settling DURING a drain (seq 2 > start 1)
    // still rejects that drain with the NEW error only.
    let rejectSecond!: (e: unknown) => void;
    const gate = new Promise<unknown>((_resolve, reject) => { rejectSecond = reject; });
    const boomDuring = new Error('during-drain boom48');
    const second = q.schedule('prop:w:during', () => gate);
    const secondOutcome = second.then(() => 'resolved', (e: unknown) => e);
    q.flush('prop:');
    const draining = q.drain('prop:');
    const drainOutcome = draining.then(() => 'resolved', (e: unknown) => e);
    rejectSecond(boomDuring);
    await expect(secondOutcome).resolves.toBe(boomDuring);
    await expect(drainOutcome).resolves.toBe(boomDuring);
    expect(q.failureGeneration()).toBe(2);
    // And the boundary moves with it: the NEXT fresh drain starts
    // at seq 2, so failure 2 is now the excluded boundary case.
    await expect(q.drain('prop:')).resolves.toBeUndefined();
  });

  it('round-48 #96: schedule TIMER-RESET leg — rescheduling the same key inside the debounce window re-arms the timer (coalesced write fires once, latest fn, at the RESET deadline)', async () => {
    vi.useFakeTimers();
    try {
      const q = new WriteQueue(150);
      const firstWrite = vi.fn(async () => 'first');
      const secondWrite = vi.fn(async () => 'second');
      const first = q.schedule('prop:w:reset', firstWrite);
      await vi.advanceTimersByTimeAsync(149);
      expect(firstWrite).not.toHaveBeenCalled(); // 1ms short of the deadline
      const second = q.schedule('prop:w:reset', secondWrite); // coalesce + reset
      await vi.advanceTimersByTimeAsync(149);
      // 298ms after the FIRST schedule but only 149ms after the
      // re-schedule: a non-reset mutant fires here.
      expect(secondWrite).not.toHaveBeenCalled();
      expect(firstWrite).not.toHaveBeenCalled(); // coalesced away, never runs
      await vi.advanceTimersByTimeAsync(1);
      expect(secondWrite).toHaveBeenCalledTimes(1);
      expect(firstWrite).not.toHaveBeenCalled();
      await expect(first).resolves.toBeUndefined(); // coalesced waiter settles with the final write
      await expect(second).resolves.toBeUndefined();
      await vi.advanceTimersByTimeAsync(1000);
      expect(secondWrite).toHaveBeenCalledTimes(1); // exactly once
    } finally {
      vi.useRealTimers();
    }
  });

  it('round-49 #96: PENDING-superseded failure VISIBILITY — a recorded failure becomes invisible to firstFailureSince while its superseding write is still PENDING (debouncing), a drain started then WAITS for the pending write and resolves on its success; if the pending write fails instead, drain + firstFailureSince surface the NEW error (seq advanced)', async () => {
    const q = new WriteQueue(60_000);
    const boom1 = new Error('first failure49');
    const first = q.schedule('prop:w:pend49', vi.fn(async () => { throw boom1; }));
    const firstOutcome = first.then(() => 'resolved', (e: unknown) => e);
    q.flush('prop:');
    await expect(firstOutcome).resolves.toBe(boom1);
    expect(q.failureGeneration()).toBe(1);
    expect(q.firstFailureSince('prop:', 0)).toEqual({ error: boom1, seq: 1, writeSeq: 1 });
    // Superseding write scheduled but still PENDING (not flushed): the
    // recorded failure is superseded-invisible — firstFailureSince
    // must NOT keep reporting boom1 while its replacement is in flight.
    let releaseSecond!: () => void;
    const secondGate = new Promise<void>((resolve) => { releaseSecond = resolve; });
    const write2 = vi.fn(async () => { await secondGate; });
    const second = q.schedule('prop:w:pend49', write2);
    expect(q.hasPending('prop:')).toBe(true);
    expect(write2).not.toHaveBeenCalled(); // still debouncing
    expect(q.firstFailureSince('prop:', 0)).toBeUndefined(); // invisible while pending
    expect(q.failureGeneration()).toBe(1); // no new failure recorded yet
    // A drain started NOW waits for the pending write instead of
    // rejecting immediately with the superseded boom1.
    let drainSettled: string | null = null;
    const draining = q.drain('prop:').then(() => { drainSettled = 'resolved'; }, () => { drainSettled = 'rejected'; });
    await actTick();
    expect(drainSettled).toBeNull();
    q.flush('prop:');
    expect(write2).toHaveBeenCalledTimes(1);
    releaseSecond();
    await expect(second).resolves.toBeUndefined();
    await draining;
    expect(drainSettled).toBe('resolved');
    expect(q.firstFailureSince('prop:', 0)).toBeUndefined();
    expect(q.failureGeneration()).toBe(1);
    // Twin: the superseding write FAILS — the NEW failure (seq 2)
    // becomes the visible one and a fresh drain rejects with it.
    const boom2 = new Error('second failure49');
    const third = q.schedule('prop:w:pend49', vi.fn(async () => { throw boom2; }));
    // While the failing write is still pending, the old record stays
    // invisible (superseded by the pending write's seq).
    expect(q.firstFailureSince('prop:', 0)).toBeUndefined();
    const thirdOutcome = third.then(() => 'resolved', (e: unknown) => e);
    q.flush('prop:');
    await expect(thirdOutcome).resolves.toBe(boom2);
    expect(q.failureGeneration()).toBe(2);
    expect(q.firstFailureSince('prop:', 0)).toEqual({ error: boom2, seq: 2, writeSeq: 3 });
    await expect(q.drain('prop:')).resolves.toBeUndefined(); // pre-drain boundary: seq == start is excluded
  });

  it('round-50 #96: SUPERSEDED-WHILE-RUNNING visibility — the running write fails AFTER a same-key reschedule: its failure is never recorded (generation stays 0, firstFailureSince undefined throughout the window), a drain STARTED in that window waits for the superseding write instead of resolving early, and the twin (superseding write fails) surfaces only the NEW error', async () => {
    const q = new WriteQueue(60_000);
    let rejectFirst!: (e: unknown) => void;
    const firstGate = new Promise<unknown>((_resolve, reject) => { rejectFirst = reject; });
    const write1 = vi.fn(() => firstGate);
    const done1 = q.schedule('prop:w:run50', write1);
    const done1Outcome = done1.then(() => 'resolved', (e: unknown) => e);
    q.flush('prop:'); // write1 RUNNING (gated)
    expect(write1).toHaveBeenCalledTimes(1);
    // Reschedule the SAME key while write1 is still running.
    let releaseSecond!: () => void;
    const secondGate = new Promise<void>((resolve) => { releaseSecond = resolve; });
    const write2 = vi.fn(async () => { await secondGate; });
    const done2 = q.schedule('prop:w:run50', write2);
    // The running write fails — superseded, so its waiter resolves
    // quietly and NO failure is recorded at any point in the window.
    rejectFirst(new Error('superseded running failure50'));
    await expect(done1Outcome).resolves.toBe('resolved');
    await actTick();
    expect(q.failureGeneration()).toBe(0);
    expect(q.firstFailureSince('prop:', 0)).toBeUndefined();
    expect(q.hasPending('prop:')).toBe(true); // superseding write still pending/queued
    // A drain started IN the window waits for the superseding write.
    let drainSettled: string | null = null;
    const draining = q.drain('prop:').then(() => { drainSettled = 'resolved'; }, () => { drainSettled = 'rejected'; });
    await actTick();
    expect(drainSettled).toBeNull();
    q.flush('prop:');
    expect(write2).toHaveBeenCalledTimes(1);
    releaseSecond();
    await expect(done2).resolves.toBeUndefined();
    await draining;
    expect(drainSettled).toBe('resolved');
    expect(q.failureGeneration()).toBe(0);
    expect(q.firstFailureSince('prop:', 0)).toBeUndefined();
    // Twin: same shape, but the superseding write FAILS — only its
    // error is ever visible.
    const q2 = new WriteQueue(60_000);
    let rejectA!: (e: unknown) => void;
    const gateA = new Promise<unknown>((_resolve, reject) => { rejectA = reject; });
    const a1 = q2.schedule('prop:w:run51', vi.fn(() => gateA));
    const a1Outcome = a1.then(() => 'resolved', (e: unknown) => e);
    q2.flush('prop:');
    const boomB = new Error('superseding failure50');
    const a2 = q2.schedule('prop:w:run51', vi.fn(async () => { throw boomB; }));
    const a2Outcome = a2.then(() => 'resolved', (e: unknown) => e);
    rejectA(new Error('superseded first failure50'));
    await expect(a1Outcome).resolves.toBe('resolved');
    expect(q2.failureGeneration()).toBe(0); // first failure never recorded
    q2.flush('prop:');
    await expect(a2Outcome).resolves.toBe(boomB);
    expect(q2.failureGeneration()).toBe(1);
    expect(q2.firstFailureSince('prop:', 0)).toEqual({ error: boomB, seq: 1, writeSeq: 2 });
  });

  it('round-51 #96: RESCHEDULE-WHILE-PENDING failure legs — replacing a still-debouncing write coalesces both waiters into the SECOND write: (A) second succeeds → the replaced first write never runs, both promises resolve, no failure recorded; (B) second FAILS → both promises reject with the second error, drain rejects it, exactly one failure recorded', async () => {
    // Leg A — replacement succeeds.
    const qa = new WriteQueue(60_000);
    const firstA = vi.fn(async () => 'first-must-not-run');
    const secondA = vi.fn(async () => 'second');
    const a1 = qa.schedule('prop:w:resched', firstA);
    const a1Outcome = a1.then(() => 'resolved', (e: unknown) => e);
    // Reschedule while the first is still PENDING (debounce not flushed).
    const a2 = qa.schedule('prop:w:resched', secondA);
    const a2Outcome = a2.then(() => 'resolved', (e: unknown) => e);
    expect(qa.hasPending('prop:w:resched')).toBe(true);
    qa.flush('prop:');
    await expect(a1Outcome).resolves.toBe('resolved');
    await expect(a2Outcome).resolves.toBe('resolved');
    expect(firstA).not.toHaveBeenCalled();
    expect(secondA).toHaveBeenCalledTimes(1);
    await expect(qa.drain('prop:')).resolves.toBeUndefined();
    expect(qa.failureGeneration()).toBe(0);
    expect(qa.firstFailureSince('prop:', 0)).toBeUndefined();
    // Leg B — replacement fails: coalesced waiters share the failure.
    const qb = new WriteQueue(60_000);
    const boom = new Error('rescheduled write exploded96');
    const firstB = vi.fn(async () => 'first-must-not-run');
    const secondB = vi.fn(async () => { throw boom; });
    const b1 = qb.schedule('prop:w:resched', firstB);
    const b1Outcome = b1.then(() => 'resolved', (e: unknown) => e);
    const b2 = qb.schedule('prop:w:resched', secondB);
    const b2Outcome = b2.then(() => 'resolved', (e: unknown) => e);
    // Drain DURING the flight (its failure window opens at drain start).
    const draining = qb.drain('prop:');
    const drainOutcome = draining.then(() => 'resolved', (e: unknown) => e);
    qb.flush('prop:');
    await expect(b1Outcome).resolves.toBe(boom);
    await expect(b2Outcome).resolves.toBe(boom);
    expect(firstB).not.toHaveBeenCalled();
    expect(secondB).toHaveBeenCalledTimes(1);
    await expect(drainOutcome).resolves.toBe(boom);
    expect(qb.failureGeneration()).toBe(1);
    expect(qb.firstFailureSince('prop:', 0)).toEqual({ error: boom, seq: 1, writeSeq: 2 });
  });
});

// Flush pending microtasks without advancing any timer.
const actTick = async (): Promise<void> => {
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
};

describe('round-52 #96 writeQueue legs', () => {
  it('earliest-seq DRAIN: with two failing keys settling B-then-A, drain rejects with the EARLIEST FAILURE-seq error (not the earliest-scheduled key, not dones order); prefix-isolated and post-settle drains resolve', async () => {
    const q = new WriteQueue(60_000);
    let rejectA!: (e: Error) => void;
    let rejectB!: (e: Error) => void;
    const gateA = new Promise<never>((_r, reject) => { rejectA = reject; });
    const gateB = new Promise<never>((_r, reject) => { rejectB = reject; });
    const boomA = new Error('A write exploded52');
    const boomB = new Error('B write exploded52');
    // Schedule A FIRST (writeSeq 1), B second (writeSeq 2)…
    const aWrite = vi.fn(() => gateA);
    const bWrite = vi.fn(() => gateB);
    const pa = q.schedule('prop:a52', aWrite);
    const paOutcome = pa.then(() => 'resolved', (e: unknown) => e);
    const pb = q.schedule('prop:b52', bWrite);
    const pbOutcome = pb.then(() => 'resolved', (e: unknown) => e);
    const draining = q.drain('prop:');
    const drainOutcome = draining.then(() => 'resolved', (e: unknown) => e);
    // …but flush B first, so B RUNS (and settles) before A despite its
    // later schedule seq. Failure seq stamps settle order: B=1, A=2.
    q.flush('prop:b52');
    q.flush('prop:a52'); // queued behind B
    expect(bWrite).toHaveBeenCalledTimes(1);
    expect(aWrite).not.toHaveBeenCalled(); // single runner
    rejectB(boomB);
    expect(await pbOutcome).toBe(boomB);
    expect(aWrite).toHaveBeenCalledTimes(1); // finish started A synchronously
    rejectA(boomA);
    expect(await paOutcome).toBe(boomA);
    // Drain surfaces the EARLIEST failure-seq error — B's — even though
    // A was scheduled first and A is alphabetically first in dones order.
    expect(await drainOutcome).toBe(boomB);
    expect(q.failureGeneration()).toBe(2);
    // writeSeq is PER-KEY (each key's first write is seq 1); the drain /
    // firstFailure ordering key is the global FAILURE seq (settle order).
    expect(q.firstFailureSince('prop:', 0)).toEqual({ error: boomB, seq: 1, writeSeq: 1 });
    expect(q.firstFailureSince('prop:', 1)).toEqual({ error: boomA, seq: 2, writeSeq: 1 });
    // Prefix isolation: an unrelated-prefix drain never sees prop failures.
    await expect(q.drain('adj:')).resolves.toBeUndefined();
    // Post-settle drain: no NEW failures since its start → resolves.
    await expect(q.drain('prop:')).resolves.toBeUndefined();
  });

  it('round-53 #96 same-key PENDING overwrite: the earliest schedule\'s waiters carry to the overwriting write — success resolves BOTH with only the latest fn run; failure rejects BOTH with the LATEST error (not a quiet early resolve)', async () => {
    // Success twin.
    {
      const q = new WriteQueue(60_000);
      const v1 = vi.fn(async () => 'v1');
      const v2 = vi.fn(async () => 'v2');
      const p1 = q.schedule('prop:w:over', v1);
      const p2 = q.schedule('prop:w:over', v2); // overwrites the PENDING entry (never flushed)
      q.flush('prop:w:over');
      await expect(p1).resolves.toBeUndefined(); // earliest waiter carried to v2
      await expect(p2).resolves.toBeUndefined();
      expect(v1).not.toHaveBeenCalled();
      expect(v2).toHaveBeenCalledTimes(1);
      await expect(q.drain('prop:')).resolves.toBeUndefined();
    }
    // Failure twin: both waiters reject with the LATEST write's error.
    {
      const q = new WriteQueue(60_000);
      const boom = new Error('latest write exploded53');
      const v1 = vi.fn(async () => 'v1');
      const v2 = vi.fn(async () => { throw boom; });
      const p1 = q.schedule('prop:w:over', v1);
      const p1Outcome = p1.then(() => 'resolved', (e: unknown) => e);
      const p2 = q.schedule('prop:w:over', v2);
      const p2Outcome = p2.then(() => 'resolved', (e: unknown) => e);
      const draining = q.drain('prop:'); // started BEFORE the failure settles: collects it
      q.flush('prop:w:over');
      expect(await p1Outcome).toBe(boom); // earliest waiter rejects with v2's error
      expect(await p2Outcome).toBe(boom);
      expect(v1).not.toHaveBeenCalled();
      expect(v2).toHaveBeenCalledTimes(1);
      await expect(draining).rejects.toBe(boom);
    }
  });

  it('round-53 #96 reschedule-while-running TIMER leg: a same-key reschedule during a gated run debounces on its own timer (restarted by a further overwrite), fires into the QUEUE behind the runner (never concurrent), coalesces over the queued entry, and starts synchronously when the runner settles', async () => {
    vi.useFakeTimers();
    try {
      const q = new WriteQueue(100);
      const events: string[] = [];
      let releaseFirst!: () => void;
      const gateFirst = new Promise<void>((resolve) => { releaseFirst = resolve; });
      const firstWrite = vi.fn(async () => { events.push('first:start'); await gateFirst; events.push('first:end'); });
      const pFirst = q.schedule('prop:w:run', firstWrite);
      q.flush('prop:w:run'); // first now RUNNING (gated)
      expect(firstWrite).toHaveBeenCalledTimes(1);
      const v2 = vi.fn(async () => { events.push('v2:start'); });
      const v3 = vi.fn(async () => { events.push('v3:start'); });
      const p2 = q.schedule('prop:w:run', v2); // pending behind the runner, timer 100ms
      await vi.advanceTimersByTimeAsync(60);
      const p3 = q.schedule('prop:w:run', v3); // overwrite: v2's timer cleared, fresh 100ms timer
      await vi.advanceTimersByTimeAsync(60); // past v2's ORIGINAL due time, before v3's
      expect(v2).not.toHaveBeenCalled();
      expect(v3).not.toHaveBeenCalled(); // restarted debounce has not fired yet
      expect(q.pendingKeys('prop:')).toEqual(['prop:w:run']);
      await vi.advanceTimersByTimeAsync(40); // v3's timer fires -> queued behind the runner
      expect(v3).not.toHaveBeenCalled(); // still not concurrent with the gated first write
      expect(q.pendingKeys('prop:')).toEqual(['prop:w:run']);
      releaseFirst();
      await pFirst;
      await p2; // carried waiter resolves with v3
      await p3;
      expect(v2).not.toHaveBeenCalled(); // coalesced away, never ran
      expect(v3).toHaveBeenCalledTimes(1);
      expect(events).toEqual(['first:start', 'first:end', 'v3:start']); // serialized, in order
      await expect(q.drain('prop:')).resolves.toBeUndefined();
    } finally {
      vi.useRealTimers();
    }
  });

  it('round-56 #96 scheduledSince UNTERMINATED fallback: a write scheduled under the separator-terminated key (propertyWriteKey form) reads as scheduled-since for the unterminated exact-key lookup, at the strict boundary too; prefix-only spellings (rai, rainX) and sibling props never match; keysScheduledSince stays prefix-based', async () => {
    vi.useFakeTimers();
    try {
      const q = new WriteQueue(100);
      const gen0 = q.scheduleGeneration();
      const w = vi.fn(async () => {});
      const pending = q.schedule(propertyWriteKey('w56', 'rain'), w); // prop:w56:rain:
      const gen1 = q.scheduleGeneration();
      expect(gen1).toBeGreaterThan(gen0);
      // Terminated exact key (the scheduled form).
      expect(q.scheduledSince('prop:w56:rain:', gen0)).toBe(true);
      expect(q.scheduledSince('prop:w56:rain:', gen1)).toBe(false); // AT boundary: excluded
      // UNTERMINATED fallback: the legacy exact-key lookup without the
      // trailing separator sees the terminated write (max of both forms).
      expect(q.scheduledSince('prop:w56:rain', gen0)).toBe(true);
      expect(q.scheduledSince('prop:w56:rain', gen1)).toBe(false);
      // Prefix-only / sibling spellings never match the fallback.
      expect(q.scheduledSince('prop:w56:rai', gen0)).toBe(false);
      expect(q.scheduledSince('prop:w56:rainX', gen0)).toBe(false);
      expect(q.scheduledSince('prop:w56:rainIntensity', gen0)).toBe(false);
      expect(q.scheduledSince('prop:w56:rain:', gen0)).toBe(true);
      // Settled writes keep their seq (the fallback survives settling).
      q.flush('prop:w56:rain:');
      await pending;
      expect(q.scheduledSince('prop:w56:rain', gen0)).toBe(true);
      expect(q.keysScheduledSince('prop:w56:rain', gen0)).toContain('prop:w56:rain:');
      // A write under the UNTERMINATED spelling reads back through both forms.
      const gen2 = q.scheduleGeneration();
      const w2 = vi.fn(async () => {});
      const pending2 = q.schedule('prop:w56:rain', w2);
      // The fallback is one-directional: the unterminated lookup sees the
      // unterminated write; the terminated lookup checks only its own
      // (earlier) seq and the double-terminated form — still false here.
      expect(q.scheduledSince('prop:w56:rain', gen2)).toBe(true);
      expect(q.scheduledSince('prop:w56:rain:', gen2)).toBe(false);
      q.flush('prop:w56:rain');
      await pending2;
    } finally {
      vi.useRealTimers();
    }
  });
});
