// @vitest-environment jsdom
// tests/gpuPicker.test.tsx — Settings › Graphics card picker.
import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';

const invokeMock = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
  convertFileSrc: (p: string) => p,
}));

import { GpuPicker, SettingsView } from '../src/components/views/SettingsView';
import { useAppStore } from '../src/store/useAppStore';
import { Dropdown } from '../src/components/Dropdown';
import { popEscapeLayer, pushEscapeLayer } from '../src/lib/escapeStack';
import { setSettingsBusy } from '../src/components/settingsBusy';

afterEach(() => { cleanup(); invokeMock.mockReset(); vi.useRealTimers(); });

const twoGpus = [
  { name: 'AMD Radeon(TM) Graphics', kind: 'integrated', inUse: false, recommended: false },
  { name: 'NVIDIA GeForce RTX 4080', kind: 'dedicated', inUse: true, recommended: true },
];

describe('GpuPicker', () => {
  it('defaults to the GPU the displays use and shows the one in use', async () => {
    invokeMock.mockResolvedValue(twoGpus);
    await act(async () => { render(<GpuPicker value="auto" onChange={vi.fn()} />); });
    expect(screen.getByRole('combobox', { name: 'Graphics card' }).textContent).toContain('NVIDIA GeForce RTX 4080 (dedicated, recommended)');
    expect(screen.getByRole('status').textContent).toBe('In use: NVIDIA GeForce RTX 4080');
  });

  it('round-35: in-use != recommended fixtures — the auto mapping follows RECOMMENDED, the status line follows IN-USE (both directions)', async () => {
    // The shared twoGpus fixture conflates the flags (NVIDIA is both), so
    // an implementation keying either surface off the wrong flag passed.
    // Leg 1: integrated RECOMMENDED but not in use; dedicated IN USE but
    // not recommended. 'auto' must land on the recommended integrated,
    // only IT carries the ', recommended' label suffix, and the status
    // line names the dedicated in-use GPU.
    const onChange = vi.fn();
    invokeMock.mockResolvedValue([
      { name: 'Integrated Recommended', kind: 'integrated', inUse: false, recommended: true },
      { name: 'Dedicated In Use', kind: 'dedicated', inUse: true, recommended: false },
    ]);
    await act(async () => { render(<GpuPicker value="auto" onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Graphics card' });
    expect(combo.textContent).toContain('Integrated Recommended (integrated, recommended)');
    expect(combo.textContent).not.toContain('Dedicated In Use');
    expect(screen.getByRole('status').textContent).toBe('In use: Dedicated In Use');
    await act(async () => { fireEvent.click(combo); });
    expect(screen.getAllByRole('option').map((o) => o.textContent)).toEqual([
      'Integrated Recommended (integrated, recommended)',
      'Dedicated In Use (dedicated)', // in-use carries NO recommended suffix
    ]);
    // Picking the in-use (non-recommended) GPU emits its adapter key, not auto.
    await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Dedicated In Use (dedicated)' })); });
    expect(onChange).toHaveBeenCalledWith('adapter:Dedicated In Use');
    cleanup();
    // Leg 2 (reverse split): recommended+in-use on the DEDICATED entry,
    // plain integrated neither. Auto maps by the recommended FLAG — the
    // integrated entry must not steal 'auto' via the kind fallback, and
    // only the recommended entry carries the suffix.
    invokeMock.mockResolvedValue([
      { name: 'Plain Integrated', kind: 'integrated', inUse: false, recommended: false },
      { name: 'Recommended Dedicated', kind: 'dedicated', inUse: true, recommended: true },
    ]);
    await act(async () => { render(<GpuPicker value="auto" onChange={onChange} />); });
    const combo2 = screen.getByRole('combobox', { name: 'Graphics card' });
    expect(combo2.textContent).toContain('Recommended Dedicated (dedicated, recommended)');
    expect(screen.getByRole('status').textContent).toBe('In use: Recommended Dedicated');
    await act(async () => { fireEvent.click(combo2); });
    expect(screen.getAllByRole('option').map((o) => o.textContent)).toEqual([
      'Plain Integrated (integrated)',
      'Recommended Dedicated (dedicated, recommended)',
    ]);
  });

  it('lists each GPU once', async () => {
    invokeMock.mockResolvedValue(twoGpus);
    const onChange = vi.fn();
    await act(async () => { render(<GpuPicker value="auto" onChange={onChange} />); });
    await act(async () => { fireEvent.click(screen.getByRole('combobox', { name: 'Graphics card' })); });
    const names = screen.getAllByRole('option').map((o) => o.textContent);
    expect(names).toEqual([
      'AMD Radeon(TM) Graphics (integrated)',
      'NVIDIA GeForce RTX 4080 (dedicated, recommended)',
    ]);
    // Mouse-open highlights the SELECTED option (auto → NVIDIA, index 1):
    // it carries is-highlighted and is the combobox's active descendant,
    // with aria-expanded reporting the open listbox.
    const combo = screen.getByRole('combobox', { name: 'Graphics card' });
    expect(combo.getAttribute('aria-expanded')).toBe('true');
    const options = screen.getAllByRole('option');
    expect(options[1].className).toContain('is-highlighted');
    expect(options[0].className).not.toContain('is-highlighted');
    expect(combo.getAttribute('aria-activedescendant')).toBe(options[1].id);
    // Activate via the option's label-span DESCENDANT (a real press lands
    // there, not on the <li>): the bubbled click must choose the option.
    const amdOption = screen.getByRole('option', { name: 'AMD Radeon(TM) Graphics (integrated)' });
    const amdSpan = amdOption.querySelector('span')!;
    expect(amdSpan).toBeTruthy();
    expect(amdSpan).not.toBe(amdOption);
    await act(async () => { fireEvent.click(amdSpan); });
    expect(onChange).toHaveBeenCalledWith('adapter:AMD Radeon(TM) Graphics');
  });

  it('clicking the trigger again toggles the dropdown closed (no change emitted)', async () => {
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [['alpha', 'Alpha'], ['beta', 'Beta']];
    await act(async () => { render(<Dropdown label="Test" value="alpha" options={options} onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Test' });
    await act(async () => { fireEvent.click(combo); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(combo.getAttribute('aria-expanded')).toBe('true');
    // A REAL press on the trigger is pointerdown THEN click: the
    // outside-pointerdown dismiss must ignore it (target is inside the
    // trigger) so the menu is still open after pointerdown alone, and the
    // click then toggles it closed. A pointerdown-toggle implementation
    // would close on pointerdown and re-open on click (net: still open).
    await act(async () => { fireEvent.pointerDown(combo); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    await act(async () => { fireEvent.click(combo); });
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    expect(onChange).not.toHaveBeenCalled();
    // And a third real press (pointerdown+click) reopens (toggle, not
    // one-way close).
    await act(async () => { fireEvent.pointerDown(combo); fireEvent.click(combo); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(onChange).not.toHaveBeenCalled();
    // The same toggle-close on a trigger DESCENDANT: a real press lands
    // on the label <span> inside the button, not the button itself. The
    // outside-pointerdown dismiss must ignore descendant targets
    // (contains(), not target===trigger), so pointerdown alone leaves
    // the menu open and the bubbled click toggles it closed. An
    // identity-check dismiss would close on pointerdown and the click
    // would reopen (net: still open).
    const labelSpan = combo.querySelector('span')!;
    expect(labelSpan).toBeTruthy();
    expect(labelSpan).not.toBe(combo);
    await act(async () => { fireEvent.pointerDown(labelSpan); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    await act(async () => { fireEvent.click(labelSpan); });
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    expect(onChange).not.toHaveBeenCalled();
  });

  it('empty adapter list keeps retrying with backoff and retains the saved name as (loading…), never (not found)', async () => {
    // An empty-but-successful gpu_list_adapters answer has NOT landed: the
    // enumeration may not be ready, and judging a saved adapter against []
    // would falsely claim "(not found)". The saved name must be retained
    // with the loading suffix while the backoff retry runs; only a landed
    // non-empty list missing the name earns "(not found)".
    vi.useFakeTimers();
    try {
      invokeMock.mockResolvedValueOnce([]).mockResolvedValue(twoGpus);
      await act(async () => { render(<GpuPicker value="adapter:Old GPU" onChange={vi.fn()} />); });
      await act(async () => {});
      const combo = screen.getByRole('combobox', { name: 'Graphics card' });
      expect(combo.textContent).toContain('Old GPU (loading…)');
      expect(combo.textContent).not.toContain('(not found)');
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(1);
      // No retry before the first backoff (500ms) elapses…
      await act(async () => { await vi.advanceTimersByTimeAsync(499); });
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(1);
      // …exactly one retry at 500ms, which lands the real list: now the
      // missing saved GPU is honestly "(not found)".
      await act(async () => { await vi.advanceTimersByTimeAsync(1); });
      await act(async () => {});
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(2);
      expect(combo.textContent).toContain('Old GPU (not found)');
    } finally {
      vi.useRealTimers();
    }
  });

  it('round-43 #96: unmount MID-BACKOFF — pending retry timer cleared on unmount: no adapter load after unmount across every backoff due time', async () => {
    vi.useFakeTimers();
    try {
      invokeMock.mockResolvedValue([]);
      const view = render(<GpuPicker value="adapter:Old GPU" onChange={vi.fn()} />);
      await act(async () => {});
      const loads = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters').length;
      expect(loads()).toBe(1);
      // Consume the first retry (+500ms lands [] again → next due +1000).
      await act(async () => { await vi.advanceTimersByTimeAsync(500); });
      expect(loads()).toBe(2);
      expect(vi.getTimerCount()).toBeGreaterThan(0); // a retry timer is pending
      view.unmount();
      // Cleanup cleared the pending retry: advancing far past every
      // backoff due time (1000/2000/4000/8000…) loads NOTHING more.
      expect(vi.getTimerCount()).toBe(0);
      await act(async () => { await vi.advanceTimersByTimeAsync(60_000); });
      expect(loads()).toBe(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it('round-44 #96: unmount with load IN FLIGHT (empty resolve) — the late empty answer schedules NO retry after unmount (no timer, no further loads)', async () => {
    vi.useFakeTimers();
    try {
      let releaseLoad!: (list: unknown) => void;
      const gate = new Promise<unknown>((resolve) => { releaseLoad = resolve; });
      invokeMock.mockImplementationOnce(() => gate);
      const view = render(<GpuPicker value="adapter:Old GPU" onChange={vi.fn()} />);
      await act(async () => {});
      const loads = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters').length;
      expect(loads()).toBe(1); // the gated load is in flight, no retry armed yet
      view.unmount();
      // The late EMPTY answer would scheduleRetry(0) if mounted — the
      // cancelled guard must return before any timer is armed.
      await act(async () => { releaseLoad([]); });
      await act(async () => {});
      expect(vi.getTimerCount()).toBe(0);
      await act(async () => { await vi.advanceTimersByTimeAsync(60_000); });
      expect(loads()).toBe(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it('round-44 #96: unmount with load IN FLIGHT (reject) — the late rejection schedules NO retry after unmount and publishes nothing', async () => {
    vi.useFakeTimers();
    try {
      let rejectLoad!: (err: unknown) => void;
      const gate = new Promise<unknown>((_resolve, reject) => { rejectLoad = reject; });
      invokeMock.mockImplementationOnce(() => gate);
      const view = render(<GpuPicker value="adapter:Old GPU" onChange={vi.fn()} />);
      await act(async () => {});
      const loads = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters').length;
      expect(loads()).toBe(1);
      view.unmount();
      await act(async () => { rejectLoad(new Error('enumeration down44')); });
      await act(async () => {});
      expect(vi.getTimerCount()).toBe(0);
      await act(async () => { await vi.advanceTimersByTimeAsync(60_000); });
      expect(loads()).toBe(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it('rejected adapter list retains the saved name with (couldn\'t load list) and retries with backoff until it lands', async () => {
    vi.useFakeTimers();
    try {
      invokeMock.mockRejectedValueOnce(new Error('enumeration down')).mockResolvedValue(twoGpus);
      await act(async () => { render(<GpuPicker value="adapter:Old GPU" onChange={vi.fn()} />); });
      await act(async () => {});
      const combo = screen.getByRole('combobox', { name: 'Graphics card' });
      // Failure retains the saved name with the couldn't-load suffix — it
      // must not claim "(not found)" for a list that never arrived.
      expect(combo.textContent).toContain("Old GPU (couldn't load list)");
      expect(combo.textContent).not.toContain('(not found)');
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(1);
      await act(async () => { await vi.advanceTimersByTimeAsync(499); });
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(1);
      await act(async () => { await vi.advanceTimersByTimeAsync(1); });
      await act(async () => {});
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(2);
      expect(combo.textContent).toContain('Old GPU (not found)');
      expect(combo.textContent).not.toContain("couldn't load list");
    } finally {
      vi.useRealTimers();
    }
  });

  it('adapter backoff GROWS 500→1000→2000→4000 and CAPS at 8000 (the 2500ms post-change reload resets the chain)', async () => {
    // Every load answers [] (never lands), so only the retry schedule is
    // observable, via invoke counts at exact fake-time boundaries.
    // Schedule, with the 2500ms post-change reload load(0) accounted for
    // (its scheduleRetry(0) CLEARS the pending 2000ms retry and restarts
    // the growth): invokes at t=0(#1), 500(#2, +500), 1500(#3, +1000),
    // 2500(#4 reload), 3000(#5, +500 — the cleared 2000ms retry due at
    // 3500 must NOT fire), 4000(#6, +1000), 6000(#7, +2000),
    // 10000(#8, +4000), 18000(#9, +8000), 26000(#10, capped +8000 —
    // uncapped 500·2^5=16000 would land at 34000).
    vi.useFakeTimers();
    try {
      invokeMock.mockResolvedValue([]);
      await act(async () => { render(<GpuPicker value="adapter:Old GPU" onChange={vi.fn()} />); });
      await act(async () => {});
      const combo = screen.getByRole('combobox', { name: 'Graphics card' });
      const gpuCalls = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters').length;
      const advanceTo = async (ms: number, expected: number, label: string) => {
        await act(async () => { await vi.advanceTimersByTimeAsync(ms); });
        await act(async () => {});
        expect(gpuCalls(), label).toBe(expected);
      };
      expect(gpuCalls()).toBe(1);
      expect(combo.textContent).toContain('Old GPU (loading…)');
      await advanceTo(499, 1, 'no retry before 500ms');
      await advanceTo(1, 2, 'retry 1 at 500ms');
      await advanceTo(999, 2, 'no retry before +1000ms');
      await advanceTo(1, 3, 'retry 2 at +1000ms (t=1500)');
      await advanceTo(999, 3, 'no reload before 2500ms');
      await advanceTo(1, 4, 'post-change reload at 2500ms resets the chain');
      await advanceTo(499, 4, 'no retry before the restarted 500ms');
      await advanceTo(1, 5, 'restarted retry at t=3000');
      await advanceTo(500, 5, 'cleared 2000ms retry does not fire at t=3500');
      await advanceTo(500, 6, 'growth resumes: +1000ms at t=4000');
      await advanceTo(1999, 6, 'no retry before +2000ms');
      await advanceTo(1, 7, 'retry at t=6000 (+2000ms)');
      await advanceTo(3999, 7, 'no retry before +4000ms');
      await advanceTo(1, 8, 'retry at t=10000 (+4000ms)');
      await advanceTo(7999, 8, 'no retry before the 8000ms cap');
      await advanceTo(1, 9, 'retry at t=18000 (+8000ms cap)');
      await advanceTo(7999, 9, 'capped again: nothing at the uncapped-16000 boundary minus 1');
      await advanceTo(1, 10, 'retry at t=26000 (cap 8000, not 16000)');
      // Still never landed: the saved name keeps its loading suffix.
      expect(combo.textContent).toContain('Old GPU (loading…)');
      expect(combo.textContent).not.toContain('(not found)');
    } finally {
      vi.useRealTimers();
    }
  });

  it('success CLEARS a pending retry (timer cleared + generation bumped): no redundant load at the old retry due time, no ≤8s poll after', async () => {
    // Sequence sized so a retry IS pending when a success lands:
    // t=0 load returns [] (not landed → retry due +500); t=500 retry []
    // (retry due +1000); t=1500 retry [] (retry due +2000 at t=3500);
    // t=2500 the post-change reload load(0) SUCCEEDS with a real list.
    // Success must clear the pending t=3500 retry timer AND bump the
    // retry generation — otherwise the stale timer fires a redundant
    // load after the good list landed (and re-arms a ≤8s poll).
    vi.useFakeTimers();
    try {
      invokeMock
        .mockResolvedValueOnce([])
        .mockResolvedValueOnce([])
        .mockResolvedValueOnce([])
        .mockResolvedValue(twoGpus);
      await act(async () => { render(<GpuPicker value="adapter:Old GPU" onChange={vi.fn()} />); });
      await act(async () => {});
      const combo = screen.getByRole('combobox', { name: 'Graphics card' });
      const gpuCalls = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters').length;
      expect(gpuCalls()).toBe(1);
      expect(combo.textContent).toContain('Old GPU (loading…)');
      await act(async () => { await vi.advanceTimersByTimeAsync(499); });
      expect(gpuCalls()).toBe(1);
      await act(async () => { await vi.advanceTimersByTimeAsync(1); }); // t=500 retry #1 → [] → retry due t=1500
      await act(async () => {});
      expect(gpuCalls()).toBe(2);
      await act(async () => { await vi.advanceTimersByTimeAsync(1000); }); // t=1500 retry #2 → [] → retry due t=3500
      await act(async () => {});
      expect(gpuCalls()).toBe(3);
      expect(combo.textContent).toContain('Old GPU (loading…)');
      // t=2500 reload SUCCEEDS while the t=3500 retry is still pending.
      await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
      await act(async () => {});
      expect(gpuCalls()).toBe(4);
      expect(combo.textContent).toContain('Old GPU (not found)');
      expect(combo.textContent).not.toContain('(loading…)');
      // The cleared retry's due time (t=3500) passes: NO redundant load.
      await act(async () => { await vi.advanceTimersByTimeAsync(999); });
      expect(gpuCalls()).toBe(4);
      await act(async () => { await vi.advanceTimersByTimeAsync(1); }); // t=3500: stale retry would have fired here
      await act(async () => {});
      expect(gpuCalls()).toBe(4);
      // And no re-armed poll afterwards either (advance well past the
      // 8000ms cap): the landed list simply stands.
      await act(async () => { await vi.advanceTimersByTimeAsync(10000); });
      await act(async () => {});
      expect(gpuCalls()).toBe(4);
      expect(combo.textContent).toContain('Old GPU (not found)');
    } finally {
      vi.useRealTimers();
    }
  });

  it('post-success 2500ms reload FAILURE keeps the landed adapters and In-use line (never blanks a good list)', async () => {
    vi.useFakeTimers();
    try {
      invokeMock
        .mockResolvedValueOnce(twoGpus)
        .mockRejectedValueOnce(new Error('reload enumeration down'))
        .mockResolvedValue(twoGpus);
      await act(async () => { render(<GpuPicker value="auto" onChange={vi.fn()} />); });
      await act(async () => {});
      const combo = screen.getByRole('combobox', { name: 'Graphics card' });
      expect(combo.textContent).toContain('NVIDIA GeForce RTX 4080 (dedicated, recommended)');
      expect(screen.getByRole('status').textContent).toBe('In use: NVIDIA GeForce RTX 4080');
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(1);
      // The post-change reload fires at exactly 2500ms — and REJECTS.
      await act(async () => { await vi.advanceTimersByTimeAsync(2499); });
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(1);
      await act(async () => { await vi.advanceTimersByTimeAsync(1); });
      await act(async () => {});
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(2);
      // The failed reload must not blank the previously landed list or the
      // In-use line: the picker still shows the recommended GPU selected.
      expect(combo.textContent).toContain('NVIDIA GeForce RTX 4080 (dedicated, recommended)');
      expect(combo.textContent).not.toContain('(loading…)');
      expect(screen.getByRole('status').textContent).toBe('In use: NVIDIA GeForce RTX 4080');
      // Its backoff retry (500ms) then succeeds with the same list, still
      // no blanking in between.
      await act(async () => { await vi.advanceTimersByTimeAsync(500); });
      await act(async () => {});
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(3);
      expect(combo.textContent).toContain('NVIDIA GeForce RTX 4080 (dedicated, recommended)');
      expect(screen.getByRole('status').textContent).toBe('In use: NVIDIA GeForce RTX 4080');
    } finally {
      vi.useRealTimers();
    }
  });

  it('post-success 2500ms reload FAILURE with a landed MISSING saved value stays "(not found)", never "(couldn\'t load list)" (hasListRef guard)', async () => {
    // The hasListRef twin of the reload-failure pin above: the saved name
    // is missing from a LANDED list, so it honestly reads "(not found)".
    // When the post-change reload then REJECTS, loadFailed must NOT be set
    // (a good list is retained for this value) — branding it "couldn't
    // load list" would retroactively claim the landed list was a failure.
    vi.useFakeTimers();
    try {
      invokeMock
        .mockResolvedValueOnce(twoGpus)
        .mockRejectedValueOnce(new Error('reload enumeration down'))
        .mockResolvedValue(twoGpus);
      await act(async () => { render(<GpuPicker value="adapter:Old GPU" onChange={vi.fn()} />); });
      await act(async () => {});
      const combo = screen.getByRole('combobox', { name: 'Graphics card' });
      expect(combo.textContent).toContain('Old GPU (not found)');
      expect(combo.textContent).not.toContain("couldn't load list");
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(1);
      await act(async () => { await vi.advanceTimersByTimeAsync(2500); });
      await act(async () => {});
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(2);
      // Reload failed, but the landed list is retained: STILL "(not found)".
      expect(combo.textContent).toContain('Old GPU (not found)');
      expect(combo.textContent).not.toContain("couldn't load list");
      expect(combo.textContent).not.toContain('(loading…)');
      // The backoff retry succeeds with the same list: verdict unchanged.
      await act(async () => { await vi.advanceTimersByTimeAsync(500); });
      await act(async () => {});
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(3);
      expect(combo.textContent).toContain('Old GPU (not found)');
      expect(combo.textContent).not.toContain("couldn't load list");
    } finally {
      vi.useRealTimers();
    }
  });

  it('rerendering the MOUNTED picker with a new adapter value reloads for that value (loading placeholder, no remount)', async () => {
    // Not cleanup+render (a remount): the same mounted instance receives a
    // new `value` prop. The effect must restart the load from the loading
    // placeholder for the NEW value — never judge the new saved name
    // against the previous value's already-landed list.
    let releaseReload!: (list: unknown) => void;
    const reloadGate = new Promise<unknown>((resolve) => { releaseReload = resolve; });
    invokeMock
      .mockResolvedValueOnce(twoGpus)
      .mockImplementationOnce(() => reloadGate)
      .mockResolvedValue(twoGpus);
    const onChange = vi.fn();
    const { rerender } = render(<GpuPicker value="adapter:AMD Radeon(TM) Graphics" onChange={onChange} />);
    await act(async () => {});
    const comboBefore = screen.getByRole('combobox', { name: 'Graphics card' });
    expect(comboBefore.textContent).toContain('AMD Radeon(TM) Graphics (integrated)');
    await act(async () => { rerender(<GpuPicker value="adapter:Old GPU" onChange={onChange} />); });
    // Same DOM element (mounted instance reconciled, not remounted)… but
    // the load for the new value is still gated, so the previous list must
    // NOT be used to judge 'Old GPU': loading placeholder, not (not found).
    const comboAfter = screen.getByRole('combobox', { name: 'Graphics card' });
    expect(comboAfter).toBe(comboBefore);
    expect(comboAfter.textContent).toContain('Old GPU (loading…)');
    expect(comboAfter.textContent).not.toContain('(not found)');
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(2);
    await act(async () => { releaseReload(twoGpus); });
    await act(async () => {});
    // Once the new value's list lands, the honestly-missing name is
    // "(not found)" — judged against THIS value's load.
    expect(comboAfter.textContent).toContain('Old GPU (not found)');
    expect(comboAfter.textContent).not.toContain('(loading…)');
  });

  it('load-token supersession: a held initial load settling AFTER the 2500ms reload overtakes it is rejected — stale success AND stale failure never publish', async () => {
    // The load token (loadTokenRef): the initial load (token N) is held
    // pending; the 2500ms post-change reload mints token N+1 and lands
    // FIRST. When the held load finally settles, its token no longer
    // matches, so neither its success nor its failure may publish,
    // blank, or schedule retries over the fresh list.
    const freshList = [{ name: 'Fresh GPU', kind: 'dedicated' as const, inUse: true, recommended: true }];
    const staleList = [{ name: 'Stale GPU', kind: 'integrated' as const, inUse: false, recommended: false }];
    const gpuCalls = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters').length;

    // --- Stale SUCCESS leg ---
    vi.useFakeTimers();
    try {
      let releaseStale!: (list: unknown) => void;
      const staleGate = new Promise<unknown>((resolve) => { releaseStale = resolve; });
      invokeMock
        .mockImplementationOnce(() => staleGate)
        .mockResolvedValue(freshList);
      await act(async () => { render(<GpuPicker value="adapter:Fresh GPU" onChange={vi.fn()} />); });
      const combo = screen.getByRole('combobox', { name: 'Graphics card' });
      expect(combo.textContent).toContain('Fresh GPU (loading…)');
      expect(gpuCalls()).toBe(1);
      // The 2500ms reload overtakes the held initial load and publishes.
      await act(async () => { await vi.advanceTimersByTimeAsync(2500); });
      await act(async () => {});
      expect(gpuCalls()).toBe(2);
      expect(combo.textContent).toContain('Fresh GPU (dedicated)');
      // The stale initial load now resolves with a DIFFERENT list: token
      // mismatch must reject its publish — the fresh verdict stands.
      await act(async () => { releaseStale(staleList); });
      await act(async () => {});
      expect(combo.textContent).toContain('Fresh GPU (dedicated)');
      expect(combo.textContent).not.toContain('Stale GPU');
      expect(combo.textContent).not.toContain('(not found)');
    } finally {
      vi.useRealTimers();
      cleanup();
      invokeMock.mockReset();
    }

    // --- Stale FAILURE leg ---
    vi.useFakeTimers();
    try {
      let rejectStale!: (err: Error) => void;
      const staleGate = new Promise<unknown>((_resolve, reject) => { rejectStale = reject; });
      invokeMock
        .mockImplementationOnce(() => staleGate)
        .mockResolvedValue(freshList);
      await act(async () => { render(<GpuPicker value="adapter:Fresh GPU" onChange={vi.fn()} />); });
      const combo = screen.getByRole('combobox', { name: 'Graphics card' });
      await act(async () => { await vi.advanceTimersByTimeAsync(2500); });
      await act(async () => {});
      expect(combo.textContent).toContain('Fresh GPU (dedicated)');
      expect(gpuCalls()).toBe(2);
      // The stale initial load REJECTS late: token mismatch must reject
      // the failure too — no loadFailed branding, and crucially NO retry
      // scheduled from the stale catch.
      await act(async () => { rejectStale(new Error('stale enumeration down')); });
      await act(async () => {});
      expect(combo.textContent).toContain('Fresh GPU (dedicated)');
      expect(combo.textContent).not.toContain("couldn't load list");
      await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
      await act(async () => {});
      expect(gpuCalls()).toBe(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it('shows older kind and name choices as the GPU they land on and keeps a missing one visible', async () => {
    invokeMock.mockResolvedValue([...twoGpus, { name: 'Intel Arc A770', kind: 'dedicated', inUse: false, recommended: false }]);
    await act(async () => { render(<GpuPicker value="integrated" onChange={vi.fn()} />); });
    expect(screen.getByRole('combobox', { name: 'Graphics card' }).textContent).toContain('AMD Radeon(TM) Graphics (integrated)');
    cleanup();
    await act(async () => { render(<GpuPicker value="adapter:NVIDIA GeForce RTX 4080" onChange={vi.fn()} />); });
    expect(screen.getByRole('combobox', { name: 'Graphics card' }).textContent).toContain('NVIDIA GeForce RTX 4080 (dedicated, recommended)');
    cleanup();
    const onChange = vi.fn();
    await act(async () => { render(<GpuPicker value="adapter:Old GPU" onChange={onChange} />); });
    await act(async () => { fireEvent.click(screen.getByRole('combobox', { name: 'Graphics card' })); });
    expect(screen.getAllByRole('option').map((o) => o.textContent)).toEqual([
      'AMD Radeon(TM) Graphics (integrated)',
      'NVIDIA GeForce RTX 4080 (dedicated, recommended)',
      'Intel Arc A770 (dedicated)',
      'Old GPU (not found)',
    ]);
    await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'NVIDIA GeForce RTX 4080 (dedicated, recommended)' })); });
    expect(onChange).toHaveBeenCalledWith('auto');
  });

  it('filters non-offerable adapters, unshifts auto when the recommended one is filtered out, and matches saved names by trim + ASCII-fold only', async () => {
    const longName = 'L'.repeat(201);
    const exactName = 'E'.repeat(200);
    invokeMock.mockResolvedValue([
      { name: longName, kind: 'dedicated', inUse: false, recommended: true },
      { name: '   ', kind: 'integrated', inUse: false },
      { name: 'AMD Radeon(TM) Graphics', kind: 'integrated', inUse: false },
      { name: exactName, kind: 'other', inUse: false },
      { name: 'ÄBC GPU', kind: 'other', inUse: false },
    ]);
    // Trim + ASCII-fold match: padded, differently-cased saved name lands on AMD.
    await act(async () => { render(<GpuPicker value="adapter:  amd radeon(tm) graphics  " onChange={vi.fn()} />); });
    const combo = screen.getByRole('combobox', { name: 'Graphics card' });
    expect(combo.textContent).toContain('AMD Radeon(TM) Graphics (integrated)');
    await act(async () => { fireEvent.click(combo); });
    // The 201-char whitespace-padded… (201 chars) and whitespace-only adapters
    // are NOT offerable; the recommended adapter is the filtered 201-char
    // one, so no mapped option carries 'auto' and it is unshifted first.
    // The exactly-200-char name IS offerable (boundary).
    expect(screen.getAllByRole('option').map((o) => o.textContent)).toEqual([
      'Automatic (recommended)',
      'AMD Radeon(TM) Graphics (integrated)',
      `${exactName} (other)`,
      'ÄBC GPU (other)',
    ]);
    await act(async () => { fireEvent.click(combo); });
    cleanup();

    // A saved name matching only a FILTERED adapter does not match (matching
    // runs over the offerable list only): honestly "(not found)".
    await act(async () => { render(<GpuPicker value={`adapter:${longName}`} onChange={vi.fn()} />); });
    expect(screen.getByRole('combobox', { name: 'Graphics card' }).textContent).toContain(`${longName} (not found)`);
    cleanup();

    // ASCII-fold only: 'ä' does NOT fold-match 'Ä' (no Unicode lowercase).
    await act(async () => { render(<GpuPicker value="adapter:äbc gpu" onChange={vi.fn()} />); });
    expect(screen.getByRole('combobox', { name: 'Graphics card' }).textContent).toContain('äbc gpu (not found)');
    cleanup();

    // …but the exact-case saved name matches.
    await act(async () => { render(<GpuPicker value="adapter:ÄBC GPU" onChange={vi.fn()} />); });
    expect(screen.getByRole('combobox', { name: 'Graphics card' }).textContent).toContain('ÄBC GPU (other)');
  });

  it('round-51 #96: EXACT offerable list — raw-length boundary counts CODE POINTS of the RAW name (padded 200-raw offerable with verbatim label; padded 201-raw excluded even though trimmed is short; astral ×101 offerable by code points), NEL-only name excluded, and null/non-string/throwing-name entries skipped entirely; the recommended offerable adapter carries the auto key in place (no unshift)', async () => {
    const padded200 = `${' '.repeat(60)}${'P'.repeat(140)}`; // raw 200, trimmed 140
    const padded201 = `${' '.repeat(60)}${'Q'.repeat(141)}`; // raw 201, trimmed 141
    const astral101 = '𝄞'.repeat(101); // 101 code points (202 UTF-16 units)
    const throwingName: Record<string, unknown> = { kind: 'other', inUse: false, recommended: false };
    Object.defineProperty(throwingName, 'name', {
      configurable: true, enumerable: true,
      get() { throw new Error('gpu name getter exploded96'); },
    });
    invokeMock.mockResolvedValue([
      throwingName,
      null,
      { name: 42, kind: 'other', inUse: false },
      { name: '\u0085\u0085', kind: 'other', inUse: false },
      { name: padded201, kind: 'dedicated', inUse: false },
      { name: padded200, kind: 'integrated', inUse: false, recommended: true },
      { name: astral101, kind: 'other', inUse: false },
      { name: 'Plain GPU', kind: 'dedicated', inUse: true },
    ]);
    const onChange = vi.fn();
    await act(async () => { render(<GpuPicker value="auto" onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Graphics card' });
    // The recommended offerable adapter (padded200) IS the auto value.
    expect(combo.textContent).toContain(`${padded200} (integrated, recommended)`);
    await act(async () => { fireEvent.click(combo); });
    expect(screen.getAllByRole('option').map((o) => o.textContent)).toEqual([
      `${padded200} (integrated, recommended)`,
      `${astral101} (other)`,
      'Plain GPU (dedicated)',
    ]);
    // Picking the padded adapter emits auto (it IS the recommended one);
    // picking Plain emits its raw adapter key.
    await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Plain GPU (dedicated)' })); });
    expect(onChange).toHaveBeenCalledWith('adapter:Plain GPU');
  });

  it('legacy kind values fall back dedicated → first non-other → first other adapter', async () => {
    // Direct: a dedicated adapter exists.
    invokeMock.mockResolvedValue([
      { name: 'AMD Radeon(TM) Graphics', kind: 'integrated', inUse: false },
      { name: 'NVIDIA GeForce RTX 4080', kind: 'dedicated', inUse: true, recommended: true },
    ]);
    await act(async () => { render(<GpuPicker value="dedicated" onChange={vi.fn()} />); });
    expect(screen.getByRole('combobox', { name: 'Graphics card' }).textContent).toContain('NVIDIA GeForce RTX 4080 (dedicated, recommended)');
    cleanup();

    // No dedicated: the first NON-OTHER adapter wins even when an 'other'
    // adapter precedes it in the list.
    invokeMock.mockResolvedValue([
      { name: 'Mystery Other', kind: 'other', inUse: false },
      { name: 'AMD Radeon(TM) Graphics', kind: 'integrated', inUse: false },
    ]);
    await act(async () => { render(<GpuPicker value="dedicated" onChange={vi.fn()} />); });
    const fellBack = screen.getByRole('combobox', { name: 'Graphics card' }).textContent;
    expect(fellBack).toContain('AMD Radeon(TM) Graphics (integrated, recommended)');
    expect(fellBack).not.toContain('Mystery Other');
    cleanup();

    // Only other-kind adapters: the legacy value lands on the FIRST other
    // adapter (which is also the recommended fallback here), not on a
    // generic Automatic label.
    invokeMock.mockResolvedValue([
      { name: 'Other One', kind: 'other', inUse: false },
      { name: 'Other Two', kind: 'other', inUse: true },
    ]);
    await act(async () => { render(<GpuPicker value="integrated" onChange={vi.fn()} />); });
    const firstOther = screen.getByRole('combobox', { name: 'Graphics card' }).textContent;
    expect(firstOther).toContain('Other One (other, recommended)');
    expect(firstOther).not.toContain('Other Two');
    expect(firstOther).not.toContain('Automatic (recommended)');
  });

  it('selects a GPU with the keyboard: arrows open and move, Enter chooses, Escape cancels', async () => {
    invokeMock.mockResolvedValue(twoGpus);
    const onChange = vi.fn();
    await act(async () => { render(<GpuPicker value="adapter:AMD Radeon(TM) Graphics" onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Graphics card' });
    combo.focus();
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Graphics card' })).toBeTruthy();
    // Opening via ArrowDown highlights the SELECTED option (AMD, index 0):
    // the combobox's active descendant is that option element.
    expect(combo.getAttribute('aria-activedescendant')).toBe(screen.getAllByRole('option')[0].id);
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(combo.getAttribute('aria-activedescendant')).toBe(screen.getAllByRole('option')[1].id);
    // Blur the trigger first: activation must RETURN focus to it (a choose()
    // that dropped its focus call would pass while focus stayed put).
    combo.blur();
    expect(document.activeElement).not.toBe(combo);
    // Held-repeat WHILE OPEN (round-20 #95): a repeat Enter arriving with
    // the menu open must be defaultPrevented on the keydown itself — jsdom
    // never synthesizes the button's native activation/reopen behind a
    // missing preventDefault, so the event's own defaultPrevented flag is
    // the only observable that the guard ran. Menu stays open, no choose.
    const heldWhileOpenEnter = new KeyboardEvent('keydown', { key: 'Enter', repeat: true, bubbles: true, cancelable: true });
    await act(async () => { combo.dispatchEvent(heldWhileOpenEnter); });
    expect(heldWhileOpenEnter.defaultPrevented).toBe(true);
    expect(onChange).not.toHaveBeenCalled();
    expect(screen.getByRole('listbox')).toBeTruthy();
    await act(async () => { fireEvent.keyDown(combo, { key: 'Enter' }); });
    // NVIDIA is the recommended GPU, so choosing it stores "auto".
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange).toHaveBeenCalledWith('auto');
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(document.activeElement).toBe(combo);
    // AUTO-REPEAT of the choosing Enter press (a held Enter key): repeat
    // keydowns must neither re-choose nor reopen the menu — the repeat
    // guard (`event.repeat` + the held-choose ref) swallows them. Without
    // it, the repeats would land as fresh Enters on the closed trigger
    // and reopen/re-choose. Each repeat is defaultPrevented on keydown.
    for (let i = 0; i < 2; i += 1) {
      const heldRepeatEnter = new KeyboardEvent('keydown', { key: 'Enter', repeat: true, bubbles: true, cancelable: true });
      await act(async () => { combo.dispatchEvent(heldRepeatEnter); });
      expect(heldRepeatEnter.defaultPrevented).toBe(true);
    }
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    // Reopen with the keyboard and cancel out: no further change.
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox')).toBeTruthy();
    await act(async () => { fireEvent.keyDown(combo, { key: 'Escape' }); });
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(onChange).toHaveBeenCalledTimes(1);

    // Held-Escape guards: repeats of the Escape that just closed must be
    // swallowed at the trigger (preventDefault + stopPropagation) instead
    // of falling through to listeners/underlayers below. A bubble-phase
    // document spy is the fall-through witness.
    const bubbleSpy = vi.fn();
    document.addEventListener('keydown', bubbleSpy);
    try {
      const heldRepeat = new KeyboardEvent('keydown', { key: 'Escape', repeat: true, bubbles: true, cancelable: true });
      await act(async () => { combo.dispatchEvent(heldRepeat); });
      expect(heldRepeat.defaultPrevented).toBe(true);
      expect(bubbleSpy).not.toHaveBeenCalled();

      // While OPEN, a held repeat is swallowed too (menu stays open; only
      // the first, non-repeat Escape closes).
      await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
      expect(screen.getByRole('listbox')).toBeTruthy();
      bubbleSpy.mockClear(); // the ArrowDown reopen itself legitimately bubbles
      const heldWhileOpen = new KeyboardEvent('keydown', { key: 'Escape', repeat: true, bubbles: true, cancelable: true });
      await act(async () => { combo.dispatchEvent(heldWhileOpen); });
      expect(heldWhileOpen.defaultPrevented).toBe(true);
      expect(screen.getByRole('listbox')).toBeTruthy();
      expect(bubbleSpy).not.toHaveBeenCalled();
      await act(async () => { fireEvent.keyDown(combo, { key: 'Escape' }); });
      expect(screen.queryByRole('listbox')).toBeNull();

      // Keyup clears the held flag: the next held repeat is STILL swallowed
      // at the trigger while held… (exercised above)…
      const heldAgain = new KeyboardEvent('keydown', { key: 'Escape', repeat: true, bubbles: true, cancelable: true });
      await act(async () => { combo.dispatchEvent(heldAgain); });
      expect(heldAgain.defaultPrevented).toBe(true);
      expect(bubbleSpy).not.toHaveBeenCalled();
      await act(async () => { fireEvent.keyUp(combo, { key: 'Escape' }); });
      // …and the DISTINGUISHING post-keyup probe is a REPEAT (round-23
      // #95): with the held flag cleared it falls through (not
      // prevented, reaches the bubble spy); if the keyup clear were
      // deleted the repeat would still be swallowed. A fresh Escape
      // would fall through either way (the swallow keys on `repeat`),
      // so it cannot pin the clear — it is asserted AFTER the repeat.
      const repeatAfterKeyup = new KeyboardEvent('keydown', { key: 'Escape', repeat: true, bubbles: true, cancelable: true });
      await act(async () => { combo.dispatchEvent(repeatAfterKeyup); });
      expect(repeatAfterKeyup.defaultPrevented).toBe(false);
      expect(bubbleSpy).toHaveBeenCalledTimes(1);
      await act(async () => { fireEvent.keyDown(combo, { key: 'Escape' }); });
      expect(bubbleSpy).toHaveBeenCalledTimes(2);
    } finally {
      document.removeEventListener('keydown', bubbleSpy);
    }
  });

  it('chooses with Space, and clamps ArrowDown at the last / ArrowUp at the first option (no wrap)', async () => {
    invokeMock.mockResolvedValue(twoGpus);
    const onChange = vi.fn();
    await act(async () => { render(<GpuPicker value="adapter:AMD Radeon(TM) Graphics" onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Graphics card' });
    combo.focus();
    const activeIndex = () => combo.getAttribute('aria-activedescendant') === screen.getAllByRole('option')[0].id ? 0
      : combo.getAttribute('aria-activedescendant') === screen.getAllByRole('option')[1].id ? 1 : -1;
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(activeIndex()).toBe(0);
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(activeIndex()).toBe(1);
    // At the last option, ArrowDown clamps (stays), it must not wrap to first.
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(activeIndex()).toBe(1);
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowUp' }); });
    expect(activeIndex()).toBe(0);
    // At the first option, ArrowUp clamps (stays), it must not wrap to last.
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowUp' }); });
    expect(activeIndex()).toBe(0);
    // Space chooses the highlighted option exactly like Enter: move to
    // NVIDIA (a different value — choosing the current one is a no-op) and
    // press Space; NVIDIA is recommended, so it stores "auto".
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(activeIndex()).toBe(1);
    // Blur first: Space activation must return focus to the trigger.
    combo.blur();
    expect(document.activeElement).not.toBe(combo);
    // Held-repeat WHILE OPEN: defaultPrevented on the keydown (round-20
    // #95, the Space twin of the Enter leg) — no choose, menu stays open.
    const heldWhileOpenSpace = new KeyboardEvent('keydown', { key: ' ', repeat: true, bubbles: true, cancelable: true });
    await act(async () => { combo.dispatchEvent(heldWhileOpenSpace); });
    expect(heldWhileOpenSpace.defaultPrevented).toBe(true);
    expect(onChange).not.toHaveBeenCalled();
    expect(screen.getByRole('listbox')).toBeTruthy();
    await act(async () => { fireEvent.keyDown(combo, { key: ' ' }); });
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange).toHaveBeenCalledWith('auto');
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(document.activeElement).toBe(combo);

    // Held Space: auto-repeat keydowns of the choosing press must neither
    // re-choose nor reopen, each defaultPrevented on the keydown itself…
    for (let i = 0; i < 2; i += 1) {
      const heldRepeatSpace = new KeyboardEvent('keydown', { key: ' ', repeat: true, bubbles: true, cancelable: true });
      await act(async () => { combo.dispatchEvent(heldRepeatSpace); });
      expect(heldRepeatSpace.defaultPrevented).toBe(true);
    }
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    // …and its keyup must be default-prevented while held, so the button's
    // native keyup activation (a synthetic click in a real browser) cannot
    // reopen the menu behind the guard. The keyup event's defaultPrevented
    // is the observable: jsdom never synthesizes that click itself.
    const heldKeyUp = new KeyboardEvent('keyup', { key: ' ', bubbles: true, cancelable: true });
    await act(async () => { combo.dispatchEvent(heldKeyUp); });
    expect(heldKeyUp.defaultPrevented).toBe(true);
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(onChange).toHaveBeenCalledTimes(1);
    // That keyup clears the held flag (a second keyup is not prevented)…
    const plainKeyUp = new KeyboardEvent('keyup', { key: ' ', bubbles: true, cancelable: true });
    await act(async () => { combo.dispatchEvent(plainKeyUp); });
    expect(plainKeyUp.defaultPrevented).toBe(false);
    // …and a genuine click still opens the menu afterwards.
    await act(async () => { fireEvent.click(combo); });
    expect(screen.getByRole('listbox')).toBeTruthy();
    await act(async () => { fireEvent.keyDown(combo, { key: 'Escape' }); });
    expect(screen.queryByRole('listbox')).toBeNull();
  });

  it('repeat-letter type-ahead cycles through same-initial options', async () => {
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [['alpha', 'Alpha'], ['alpine', 'Alpine'], ['beta', 'Beta']];
    await act(async () => { render(<Dropdown label="Test" value="alpha" options={options} onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Test' });
    combo.focus();
    const highlighted = () => screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'));
    // First 'a' jumps to the first A option and opens…
    await act(async () => { fireEvent.keyDown(combo, { key: 'a' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(highlighted()).toBe(0);
    // …repeating 'a' cycles to the NEXT A option instead of searching for
    // the unmatchable prefix "aa", then wraps back to the first.
    await act(async () => { fireEvent.keyDown(combo, { key: 'a' }); });
    expect(highlighted()).toBe(1);
    await act(async () => { fireEvent.keyDown(combo, { key: 'a' }); });
    expect(highlighted()).toBe(0);
    // One more repeat cycles forward again; Enter on Alpine (not the
    // current Alpha value, which would be a no-op choice) emits it.
    await act(async () => { fireEvent.keyDown(combo, { key: 'a' }); });
    expect(highlighted()).toBe(1);
    await act(async () => { fireEvent.keyDown(combo, { key: 'Enter' }); });
    expect(onChange).toHaveBeenCalledWith('alpine');
  });

  it('type-ahead window expiry: after 650ms the prefix resets (disambiguated from wrap/cycle)', async () => {
    vi.useFakeTimers();
    try {
      const onChange = vi.fn();
      const options: Array<readonly [string, string]> = [['alpha', 'Alpha'], ['alpine', 'Alpine'], ['beta', 'Beta']];
      await act(async () => { render(<Dropdown label="Test" value="alpha" options={options} onChange={onChange} />); });
      const combo = screen.getByRole('combobox', { name: 'Test' });
      combo.focus();
      const highlighted = () => screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'));
      // First 'a' opens at the first A option…
      await act(async () => { fireEvent.keyDown(combo, { key: 'a' }); });
      expect(highlighted()).toBe(0);
      // …an immediate repeat cycles to the next A option…
      await act(async () => { fireEvent.keyDown(combo, { key: 'a' }); });
      expect(highlighted()).toBe(1);
      // After the window expires, type a DIFFERENT letter. A fresh search
      // lands on Beta (2); a stale accumulated prefix 'aab' would match
      // nothing and leave Alpine highlighted — and cycling 'a' here would
      // wrap to Alpha (0), which is exactly why 'a' cannot disambiguate
      // expiry from wrap. 'b' can.
      await act(async () => { await vi.advanceTimersByTimeAsync(700); });
      await act(async () => { fireEvent.keyDown(combo, { key: 'b' }); });
      expect(highlighted()).toBe(2);
      // Inside the NEW window, 'a' after a wait starts fresh at Alpha, and
      // an immediate repeat cycles again — the reset is repeatable.
      await act(async () => { await vi.advanceTimersByTimeAsync(700); });
      await act(async () => { fireEvent.keyDown(combo, { key: 'a' }); });
      expect(highlighted()).toBe(0);
      await act(async () => { fireEvent.keyDown(combo, { key: 'a' }); });
      expect(highlighted()).toBe(1);
      await act(async () => { fireEvent.keyDown(combo, { key: 'Enter' }); });
      expect(onChange).toHaveBeenCalledWith('alpine');
    } finally {
      vi.useRealTimers();
    }
  });

  it('type-ahead window boundary: a letter at 649ms still accumulates, at 651ms it starts fresh (650ms window)', async () => {
    // The expiry test above advances 700ms, which a mutant shrinking the
    // window (say to 500ms) or growing it (say to 800ms) would both pass.
    // Pin BOTH sides of the exact 650ms boundary: 649ms accumulates onto the
    // previous prefix, 651ms starts a fresh search.
    vi.useFakeTimers();
    try {
      const onChange = vi.fn();
      const options: Array<readonly [string, string]> = [
        ['alpine', 'Alpine'], ['apple', 'Apple'], ['apricot', 'Apricot'], ['beta', 'Beta'],
      ];
      await act(async () => { render(<Dropdown label="Test" value="beta" options={options} onChange={onChange} />); });
      const combo = screen.getByRole('combobox', { name: 'Test' });
      combo.focus();
      const highlighted = () => screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'));
      await act(async () => { fireEvent.keyDown(combo, { key: 'a' }); });
      expect(highlighted()).toBe(0); // Alpine
      // 649ms later (inside the window): 'p' ACCUMULATES to prefix 'ap' and
      // lands on Apple — a fresh single-letter 'p' search matches nothing
      // and would leave Alpine highlighted.
      await act(async () => { await vi.advanceTimersByTimeAsync(649); });
      await act(async () => { fireEvent.keyDown(combo, { key: 'p' }); });
      expect(highlighted()).toBe(1); // Apple via accumulated 'ap'
      // 651ms after that (outside the window): 'b' starts FRESH and lands on
      // Beta — an accumulated 'apb' prefix would match nothing and stay.
      await act(async () => { await vi.advanceTimersByTimeAsync(651); });
      await act(async () => { fireEvent.keyDown(combo, { key: 'b' }); });
      expect(highlighted()).toBe(3); // Beta via fresh 'b'
    } finally {
      vi.useRealTimers();
    }
  });

  it('fast multi-letter type-ahead refines by prefix accumulation in-window ("ap" -> "apr")', async () => {
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [
      ['alpine', 'Alpine'], ['apple', 'Apple'], ['apricot', 'Apricot'], ['beta', 'Beta'],
    ];
    await act(async () => { render(<Dropdown label="Test" value="beta" options={options} onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Test' });
    combo.focus();
    const highlighted = () => screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'));
    // 'a' lands on the first A option…
    await act(async () => { fireEvent.keyDown(combo, { key: 'a' }); });
    expect(highlighted()).toBe(0);
    // …and a fast 'p' REFINES the accumulated prefix to 'ap' (Apple), which
    // a single-letter search could never reach ('p' matches nothing, and a
    // repeat-cycle would go back to an 'a' option).
    await act(async () => { fireEvent.keyDown(combo, { key: 'p' }); });
    expect(highlighted()).toBe(1);
    // One more fast letter refines further to 'apr' (Apricot).
    await act(async () => { fireEvent.keyDown(combo, { key: 'r' }); });
    expect(highlighted()).toBe(2);
    await act(async () => { fireEvent.keyDown(combo, { key: 'Enter' }); });
    expect(onChange).toHaveBeenCalledWith('apricot');
  });

  it('round-55 #96: MODIFIER type-ahead — Ctrl/Meta/Alt+letter never type-aheads (closed stays closed, key unclaimed, prefix un-accumulated), while Shift+letter (uppercase) still type-aheads normally', async () => {
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [
      ['alpine', 'Alpine'], ['apple', 'Apple'], ['apricot', 'Apricot'], ['beta', 'Beta'],
    ];
    await act(async () => { render(<Dropdown label="Test" value="beta" options={options} onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Test' });
    combo.focus();
    const highlighted = () => (screen.queryAllByRole('option').length > 0
      ? screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'))
      : -1);
    // Closed: every modifier+letter passes through unclaimed, menu stays closed.
    for (const mod of [{ ctrlKey: true }, { metaKey: true }, { altKey: true }]) {
      expect(fireEvent.keyDown(combo, { key: 'a', ...mod })).toBe(true);
      expect(screen.queryByRole('listbox')).toBeNull();
    }
    // Plain 'a' opens at Alpine; Ctrl+'p' must NOT refine the prefix to 'ap'.
    await act(async () => { fireEvent.keyDown(combo, { key: 'a' }); });
    expect(highlighted()).toBe(0); // Alpine
    expect(fireEvent.keyDown(combo, { key: 'p', ctrlKey: true })).toBe(true);
    expect(highlighted()).toBe(0); // still Alpine: Ctrl+p neither refined nor accumulated
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    // Plain 'r' now accumulates onto 'a' only ('ar' — no match, stays Alpine).
    // Had Ctrl+p accumulated, the prefix would be 'apr' and Apricot (2) would highlight.
    await act(async () => { fireEvent.keyDown(combo, { key: 'r' }); });
    expect(highlighted()).toBe(0);
    await act(async () => { fireEvent.keyDown(combo, { key: 'Escape' }); });
    expect(screen.queryByRole('listbox')).toBeNull();
    // Shift+letter is plain type-ahead (only meta/ctrl/alt are excluded).
    await act(async () => { fireEvent.keyDown(combo, { key: 'B', shiftKey: true }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(highlighted()).toBe(3); // Beta via uppercase 'B'
  });

  it('closed combobox exposes no aria-activedescendant and no aria-controls; open ones point at real elements', async () => {
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [['alpha', 'Alpha'], ['alpine', 'Alpine'], ['beta', 'Beta']];
    await act(async () => { render(<Dropdown label="Test" value="alpha" options={options} onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Test' });
    // Closed: no active descendant (absent/empty) and no dangling controls
    // reference — there is no listbox element for either to point at.
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    expect(combo.getAttribute('aria-activedescendant') === null || combo.getAttribute('aria-activedescendant') === '').toBe(true);
    expect(combo.getAttribute('aria-controls')).toBeNull();
    expect(screen.queryByRole('listbox')).toBeNull();
    // Open: both attributes resolve to elements that actually exist.
    combo.focus();
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    const listbox = screen.getByRole('listbox', { name: 'Test' });
    expect(combo.getAttribute('aria-controls')).toBe(listbox.id);
    expect(document.getElementById(combo.getAttribute('aria-controls')!)).toBe(listbox);
    const activeId = combo.getAttribute('aria-activedescendant');
    expect(activeId).toBeTruthy();
    expect(document.getElementById(activeId!)?.getAttribute('role')).toBe('option');
  });

  it('aria-selected follows the VALUE predicate (key === value), not the active/highlighted index', async () => {
    // Dropdown renders aria-selected={key === value} while is-highlighted
    // follows the ACTIVE index. Keyboard-moving the highlight must not
    // move aria-selected: a predicate mistakenly keyed on the active
    // index would report the highlighted option as selected.
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [['alpha', 'Alpha'], ['alpine', 'Alpine'], ['beta', 'Beta']];
    await act(async () => { render(<Dropdown label="Test" value="alpha" options={options} onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Test' });
    combo.focus();
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    let opts = screen.getAllByRole('option');
    expect(opts.map((o) => o.getAttribute('aria-selected'))).toEqual(['true', 'false', 'false']);
    expect(opts[0].className).toContain('is-highlighted');
    // Move the ACTIVE index to Alpine (highlight + activedescendant)…
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    opts = screen.getAllByRole('option');
    expect(opts[1].className).toContain('is-highlighted');
    expect(combo.getAttribute('aria-activedescendant')).toBe(opts[1].id);
    // …aria-selected still marks ONLY the value (alpha) as selected.
    expect(opts.map((o) => o.getAttribute('aria-selected'))).toEqual(['true', 'false', 'false']);
  });

  it('scrollIntoView is called on the ACTIVE option when the active index changes (jsdom stub records calls)', async () => {
    // jsdom has no scrollIntoView: stub it on the prototype recording
    // (element, arg) per call, so the open-commit + active-change layout
    // effect (Dropdown.tsx: menu.children[active].scrollIntoView
    // ({block:'nearest'})) is observable rather than a silent no-op.
    const calls: Array<{ el: Element; arg: unknown }> = [];
    const original = Element.prototype.scrollIntoView;
    Element.prototype.scrollIntoView = vi.fn(function (this: Element, arg?: unknown) {
      calls.push({ el: this, arg });
    }) as typeof Element.prototype.scrollIntoView;
    try {
      const onChange = vi.fn();
      const options: Array<readonly [string, string]> = [['alpha', 'Alpha'], ['alpine', 'Alpine'], ['beta', 'Beta']];
      await act(async () => { render(<Dropdown label="Test" value="alpha" options={options} onChange={onChange} />); });
      const combo = screen.getByRole('combobox', { name: 'Test' });
      // Non-zero trigger rect (the file's placement pattern): jsdom's
      // all-zero rect makes place() bail before committing a position,
      // and the scroll-into-view effect is guarded on a committed
      // placement — without this the effect can never run here.
      combo.getBoundingClientRect = () => ({
        x: 0, y: 10, left: 0, right: 120, top: 10, bottom: 42, width: 120, height: 32,
        toJSON() { return {}; },
      }) as DOMRect;
      combo.focus();
      await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
      const opts = screen.getAllByRole('option');
      // Opening calls it on the initially active (selected) option.
      expect(calls.some((c) => c.el === opts[0] && (c.arg as { block?: string })?.block === 'nearest')).toBe(true);
      calls.length = 0;
      // An active-index change scrolls the NEW active option into view.
      await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
      expect(calls).toHaveLength(1);
      expect(calls[0].el).toBe(opts[1]);
      expect(calls[0].arg).toEqual({ block: 'nearest' });
    } finally {
      if (original) Element.prototype.scrollIntoView = original;
      else delete (Element.prototype as unknown as Record<string, unknown>).scrollIntoView;
    }
  });

  it('a stationary pointer does not steal the active option during keyboard navigation (mouseEnter guard)', async () => {
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [['alpha', 'Alpha'], ['alpine', 'Alpine'], ['beta', 'Beta']];
    await act(async () => { render(<Dropdown label="Test" value="alpha" options={options} onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Test' });
    combo.focus();
    const highlighted = () => screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'));
    // Open and keyboard-move to Alpine (1).
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(highlighted()).toBe(1);
    const listbox = screen.getByRole('listbox', { name: 'Test' });
    // The pointer sits still at (10, 10) while keyboard scrolling moves
    // Alpha under it: mouseMove records the position, then the mouseEnter
    // Alpha fires with UNCHANGED coordinates — the guard must keep Alpine.
    await act(async () => { fireEvent.mouseMove(listbox, { clientX: 10, clientY: 10 }); });
    await act(async () => { fireEvent.mouseOver(screen.getAllByRole('option')[0], { clientX: 10, clientY: 10 }); });
    expect(highlighted()).toBe(1);
    // The keyboard-active flag rides along: still set after the guarded
    // (stationary) enter — it is what suppresses the hover paint — …
    expect(listbox.getAttribute('data-keyboard-active')).toBe('true');
    // Positive control: a REAL pointer move (changed coordinates) onto Alpha
    // does highlight it — the guard is coordinate-based, not mouse-off. (No
    // mouseMove at the new coordinates first: in a real browser the enter
    // fires before any move over the new item, against the last recorded
    // position (10,10).)
    await act(async () => { fireEvent.mouseOver(screen.getAllByRole('option')[0], { clientX: 30, clientY: 10 }); });
    expect(highlighted()).toBe(0);
    // …and a genuine pointer takeover CLEARS the flag.
    expect(screen.getByRole('listbox', { name: 'Test' }).getAttribute('data-keyboard-active')).toBeNull();
  });

  it('stationary-cursor guard survives close/reopen seeding, and a vertical-only move counts as a real move', async () => {
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [['alpha', 'Alpha'], ['alpine', 'Alpine'], ['beta', 'Beta']];
    await act(async () => { render(<Dropdown label="Test" value="alpha" options={options} onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Test' });
    combo.focus();
    const highlighted = () => screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'));
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(highlighted()).toBe(1);
    // Pointer rests at (10,10) over the menu, then the menu closes…
    await act(async () => { fireEvent.mouseMove(screen.getByRole('listbox', { name: 'Test' }), { clientX: 10, clientY: 10 }); });
    await act(async () => { fireEvent.keyDown(combo, { key: 'Escape' }); });
    expect(screen.queryByRole('listbox')).toBeNull();
    // …and reopens: active reseeds to the SELECTED option (Alpha)…
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(highlighted()).toBe(0);
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(highlighted()).toBe(1);
    // …and the pre-close stationary position still guards: Alpha scrolling
    // under the unmoved cursor at the SAME (10,10) must not steal the
    // keyboard-active Alpine. (If reopen cleared the seed, this enter would
    // drag active to Alpha.)
    await act(async () => { fireEvent.mouseOver(screen.getAllByRole('option')[0], { clientX: 10, clientY: 10 }); });
    expect(highlighted()).toBe(1);
    expect(screen.getByRole('listbox', { name: 'Test' }).getAttribute('data-keyboard-active')).toBe('true');
    // Genuine mouseEnter semantics, per the Dropdown handler shape
    // (ul onMouseMove tracks; li onMouseEnter applies): a vertical-only
    // move WITHIN the same item is a mouseMove, and real browsers do NOT
    // refire mouseEnter for within-item moves — so this must only update
    // the tracker to (10,30) and must NOT drag the highlight to Alpha.
    // (A synthetic mouseOver here would manufacture an enter no real
    // within-item move produces.)
    await act(async () => { fireEvent.mouseMove(screen.getAllByRole('option')[0], { clientX: 10, clientY: 30 }); });
    expect(highlighted()).toBe(1);
    expect(screen.getByRole('listbox', { name: 'Test' }).getAttribute('data-keyboard-active')).toBe('true');
    // Positive control: a genuine RE-ENTRY at changed coordinates IS a new
    // mouseEnter against a different last position, and highlights Alpha.
    await act(async () => { fireEvent.mouseOver(screen.getAllByRole('option')[0], { clientX: 30, clientY: 30 }); });
    expect(highlighted()).toBe(0);
    expect(screen.getByRole('listbox', { name: 'Test' }).getAttribute('data-keyboard-active')).toBeNull();
  });

  it('stationary-cursor guard uses a pointer position seeded while the dropdown was CLOSED (always-on window tracker)', async () => {
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [['alpha', 'Alpha'], ['alpine', 'Alpine'], ['beta', 'Beta']];
    await act(async () => { render(<Dropdown label="Test" value="alpha" options={options} onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Test' });
    combo.focus();
    const highlighted = () => screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'));
    // Seed the pointer at (10,10) while CLOSED: no menu exists yet, so only
    // the always-mounted WINDOW mousemove tracker can record it (the ul's
    // React onMouseMove is unmounted). Deleting that tracker effect would
    // leave no seed and fail the guard assertion below.
    expect(screen.queryByRole('listbox')).toBeNull();
    await act(async () => { fireEvent.mouseMove(document.body, { clientX: 10, clientY: 10 }); });
    // Open (seeds at selected Alpha) and keyboard-move to Alpine.
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(highlighted()).toBe(0);
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(highlighted()).toBe(1);
    // Alpha scrolls under the stationary (10,10) cursor: the enter fires
    // with unchanged coordinates vs the CLOSED-seeded position, so the
    // guard must keep the keyboard-active Alpine.
    await act(async () => { fireEvent.mouseOver(screen.getAllByRole('option')[0], { clientX: 10, clientY: 10 }); });
    expect(highlighted()).toBe(1);
    expect(screen.getByRole('listbox', { name: 'Test' }).getAttribute('data-keyboard-active')).toBe('true');
  });

  it('a genuine mouseEnter with ONLY the vertical coordinate changed still highlights (stationary guard compares both axes)', async () => {
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [['alpha', 'Alpha'], ['alpine', 'Alpine'], ['beta', 'Beta']];
    await act(async () => { render(<Dropdown label="Test" value="alpha" options={options} onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Test' });
    combo.focus();
    const highlighted = () => screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'));
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(highlighted()).toBe(1);
    // Seed the last real pointer position at (10, 10) over the menu.
    await act(async () => { fireEvent.mouseMove(screen.getByRole('listbox', { name: 'Test' }), { clientX: 10, clientY: 10 }); });
    // Genuine re-entry onto Alpha at (10, 30): ONLY clientY moved. The
    // stationary guard must compare BOTH coordinates — an x-only (or
    // y-only) comparison would wrongly drop this real pointer move and
    // leave the keyboard-active Alpine highlighted.
    await act(async () => { fireEvent.mouseOver(screen.getAllByRole('option')[0], { clientX: 10, clientY: 30 }); });
    expect(highlighted()).toBe(0);
    expect(screen.getByRole('listbox', { name: 'Test' }).getAttribute('data-keyboard-active')).toBeNull();
    expect(combo.getAttribute('aria-activedescendant')).toBe(screen.getAllByRole('option')[0].id);
    // Contrast: a same-coordinates re-entry (item scrolled under a truly
    // stationary cursor) is still guarded after that genuine move.
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(highlighted()).toBe(1);
    expect(screen.getByRole('listbox', { name: 'Test' }).getAttribute('data-keyboard-active')).toBe('true');
    await act(async () => { fireEvent.mouseOver(screen.getAllByRole('option')[0], { clientX: 10, clientY: 30 }); });
    expect(highlighted()).toBe(1);
    expect(screen.getByRole('listbox', { name: 'Test' }).getAttribute('data-keyboard-active')).toBe('true');
  });

  it('scroll closes an open dropdown only when its trigger has scrolled fully offscreen', async () => {
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [['a', 'Alpha'], ['b', 'Beta'], ['c', 'Gamma']];
    await act(async () => { render(<Dropdown label="Test" value="a" options={options} onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Test' }) as HTMLButtonElement;
    combo.focus();
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    const rect = (top: number, left = 0) => ({
      x: left, y: top, left, right: left + 120, top, bottom: top + 32, width: 120, height: 32,
      toJSON() { return {}; },
    }) as DOMRect;
    // Onscreen trigger: a scroll-triggered placement pass must NOT close.
    combo.getBoundingClientRect = () => rect(10);
    await act(async () => { window.dispatchEvent(new Event('scroll')); });
    await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(combo.getAttribute('aria-expanded')).toBe('true');
    // Onscreen placement is BELOW: top = trigger bottom (42) + gap (5),
    // no bottom anchoring.
    await vi.waitFor(() => expect((screen.getByRole('listbox', { name: 'Test' }) as HTMLElement).style.top).toBe('47px'));
    expect((screen.getByRole('listbox', { name: 'Test' }) as HTMLElement).style.bottom).toBe('');
    // PARTIALLY offscreen (bottom past the viewport edge, top still inside):
    // the trigger is still reachable, so the menu must NOT close — only a
    // FULLY offscreen trigger detaches it.
    combo.getBoundingClientRect = () => rect(window.innerHeight - 10);
    await act(async () => { window.dispatchEvent(new Event('scroll')); });
    await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(combo.getAttribute('aria-expanded')).toBe('true');
    // …and placement FLIPS UP: with only 22px of trigger visible at the
    // bottom edge there is no room below, so the list anchors by bottom
    // (innerHeight - triggerTop + gap = 10 + 5) with NO top — staying open
    // at the old below-position would hang the list off-screen.
    await vi.waitFor(() => expect((screen.getByRole('listbox', { name: 'Test' }) as HTMLElement).style.bottom).toBe('15px'));
    expect((screen.getByRole('listbox', { name: 'Test' }) as HTMLElement).style.top).toBe('');
    // PARTIALLY offscreen horizontally at the RIGHT edge (left inside the
    // viewport, right past it): still reachable — must NOT close.
    combo.getBoundingClientRect = () => rect(10, window.innerWidth - 10);
    await act(async () => { window.dispatchEvent(new Event('scroll')); });
    await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(combo.getAttribute('aria-expanded')).toBe('true');
    // Horizontal clamp at the right edge (round-20 #95): width is
    // max(148, rect.width 120) = 148, so left clamps to
    // innerWidth - 148 - inset(8) — the menu's right edge lands exactly
    // inset from the viewport edge instead of hanging off it. `right` is
    // never written by the placement (left-anchored only).
    await vi.waitFor(() => expect((screen.getByRole('listbox', { name: 'Test' }) as HTMLElement).style.left)
      .toBe(`${window.innerWidth - 148 - 8}px`));
    expect((screen.getByRole('listbox', { name: 'Test' }) as HTMLElement).style.right).toBe('');
    // PARTIALLY offscreen at the LEFT edge (left past 0, right still
    // inside): likewise must NOT close.
    combo.getBoundingClientRect = () => rect(10, -60);
    await act(async () => { window.dispatchEvent(new Event('scroll')); });
    await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(combo.getAttribute('aria-expanded')).toBe('true');
    // Horizontal clamp at the left edge: rect.left -60 clamps UP to the
    // inset (8px) — never a negative off-screen left. `right` stays unset.
    await vi.waitFor(() => expect((screen.getByRole('listbox', { name: 'Test' }) as HTMLElement).style.left).toBe('8px'));
    expect((screen.getByRole('listbox', { name: 'Test' }) as HTMLElement).style.right).toBe('');
    // PARTIALLY offscreen at the TOP edge (top above the viewport, bottom
    // still inside): still reachable — must NOT close.
    combo.getBoundingClientRect = () => rect(-20);
    await act(async () => { window.dispatchEvent(new Event('scroll')); });
    await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(combo.getAttribute('aria-expanded')).toBe('true');
    // EXACT top edge (bottom === 0): the trigger is fully clipped at the
    // boundary (<= 0) and closes — an off-by-one (< 0) would leave a
    // detached menu floating at the edge.
    combo.getBoundingClientRect = () => rect(-32);
    await act(async () => { window.dispatchEvent(new Event('scroll')); });
    await vi.waitFor(() => expect(screen.queryByRole('listbox')).toBeNull());
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    // Reopen, then the EXACT left edge (right === 0, <=) closes — the
    // horizontal twin of the exact-top case above; a `< 0` off-by-one
    // would leave the menu floating at the boundary.
    combo.getBoundingClientRect = () => rect(10);
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    combo.getBoundingClientRect = () => rect(10, -120); // right === 0 exactly
    await act(async () => { window.dispatchEvent(new Event('scroll')); });
    await vi.waitFor(() => expect(screen.queryByRole('listbox')).toBeNull());
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    // Reopen, then the EXACT right edge (left === innerWidth, >=) closes.
    combo.getBoundingClientRect = () => rect(10);
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    combo.getBoundingClientRect = () => rect(10, window.innerWidth);
    await act(async () => { window.dispatchEvent(new Event('scroll')); });
    await vi.waitFor(() => expect(screen.queryByRole('listbox')).toBeNull());
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    // Reopen, then the EXACT bottom edge (top === innerHeight, >=) closes.
    combo.getBoundingClientRect = () => rect(10);
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    combo.getBoundingClientRect = () => rect(window.innerHeight);
    await act(async () => { window.dispatchEvent(new Event('scroll')); });
    await vi.waitFor(() => expect(screen.queryByRole('listbox')).toBeNull());
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    // Reopen for the fully-offscreen horizontal phase below.
    combo.getBoundingClientRect = () => rect(10);
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    // Fully offscreen HORIZONTALLY (left past the viewport's right edge):
    // detached sideways closes it exactly like the vertical case.
    combo.getBoundingClientRect = () => rect(10, window.innerWidth + 50);
    await act(async () => { window.dispatchEvent(new Event('scroll')); });
    await vi.waitFor(() => expect(screen.queryByRole('listbox')).toBeNull());
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    expect(onChange).not.toHaveBeenCalled();
    // Reopen for the fully-below phase.
    combo.getBoundingClientRect = () => rect(10);
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    // Trigger fully below the viewport: the placement pass on scroll closes
    // the detached menu (no change emitted) instead of leaving it floating
    // over unrelated content.
    combo.getBoundingClientRect = () => rect(window.innerHeight + 100);
    await act(async () => { window.dispatchEvent(new Event('scroll')); });
    await vi.waitFor(() => expect(screen.queryByRole('listbox')).toBeNull());
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    expect(onChange).not.toHaveBeenCalled();
  });

  it('a scrollable ANCESTOR container clips the trigger: capture-phase container scroll closes only once the trigger leaves the container (still inside the viewport)', async () => {
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [['a', 'Alpha'], ['b', 'Beta'], ['c', 'Gamma']];
    await act(async () => {
      render(
        <div style={{ overflowY: 'auto', overflowX: 'hidden' }}>
          <Dropdown label="Test" value="a" options={options} onChange={onChange} />
        </div>,
      );
    });
    const combo = screen.getByRole('combobox', { name: 'Test' }) as HTMLButtonElement;
    const container = combo.parentElement!.parentElement! as HTMLElement;
    expect(getComputedStyle(container).overflowY).toBe('auto');
    combo.focus();
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    const rect = (top: number, left = 0) => ({
      x: left, y: top, left, right: left + 120, top, bottom: top + 32, width: 120, height: 32,
      toJSON() { return {}; },
    }) as DOMRect;
    // The container's visible clip window is y 100..300 (jsdom viewport is
    // 1024x768, so everything below is still ON-screen in the window).
    container.getBoundingClientRect = () => ({ ...rect(100), bottom: 300, height: 200, width: 400, right: 400 }) as DOMRect;
    const scrollContainer = async () => {
      await act(async () => { fireEvent.scroll(container); });
      await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    };
    // Trigger INSIDE the container clip: a (capture-phase) container scroll
    // triggers a placement pass but must NOT close.
    combo.getBoundingClientRect = () => rect(150);
    await scrollContainer();
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(combo.getAttribute('aria-expanded')).toBe('true');
    // Trigger fully ABOVE the container clip (bottom 42 <= clipTop 100),
    // though still inside the window viewport: the container scroll must
    // close it. A window-only clip (the test above) would keep it open.
    combo.getBoundingClientRect = () => rect(10);
    await scrollContainer();
    await vi.waitFor(() => expect(screen.queryByRole('listbox')).toBeNull());
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    expect(onChange).not.toHaveBeenCalled();
    // Reopen with the trigger inside the clip again, then scroll it fully
    // BELOW the container (top 400 >= clipBottom 300, still in viewport):
    // closes by the same container clip from the other side.
    combo.getBoundingClientRect = () => rect(150);
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    combo.getBoundingClientRect = () => rect(400);
    await scrollContainer();
    await vi.waitFor(() => expect(screen.queryByRole('listbox')).toBeNull());
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    expect(onChange).not.toHaveBeenCalled();
    // HORIZONTAL exits against the same container clip, with the
    // container's clip window moved right (x 200..600, y 100..300) so the
    // window clip alone cannot explain the closes: a trigger fully LEFT
    // of clipLeft (right 170 <= 200, still on-screen) closes…
    container.getBoundingClientRect = () => ({ ...rect(100, 200), bottom: 300, height: 200, width: 400, right: 600 }) as DOMRect;
    combo.getBoundingClientRect = () => rect(150, 250);
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    // PARTIALLY left of clipLeft (left 150 < 200, right 270 > 200): part of
    // the trigger is still inside the container clip — must NOT close.
    combo.getBoundingClientRect = () => rect(150, 150);
    await scrollContainer();
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(combo.getAttribute('aria-expanded')).toBe('true');
    // PARTIALLY right of clipRight (left 550 < 600, right 670 > 600): also
    // still inside — must NOT close.
    combo.getBoundingClientRect = () => rect(150, 550);
    await scrollContainer();
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(combo.getAttribute('aria-expanded')).toBe('true');
    combo.getBoundingClientRect = () => rect(150, 50);
    await scrollContainer();
    await vi.waitFor(() => expect(screen.queryByRole('listbox')).toBeNull());
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    expect(onChange).not.toHaveBeenCalled();
    // …and fully RIGHT of clipRight (left 650 >= 600, still on-screen).
    combo.getBoundingClientRect = () => rect(150, 250);
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    // Partial-right again on this reopen (left 550 < 600): stays open…
    combo.getBoundingClientRect = () => rect(150, 550);
    await scrollContainer();
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(combo.getAttribute('aria-expanded')).toBe('true');
    combo.getBoundingClientRect = () => rect(150, 650);
    await scrollContainer();
    await vi.waitFor(() => expect(screen.queryByRole('listbox')).toBeNull());
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    expect(onChange).not.toHaveBeenCalled();
  });

  it('a HIDDEN-only ancestor (overflow hidden, no auto/scroll) still clips the trigger out', async () => {
    // The clip walk matches overflow hidden/clip as well as auto/scroll:
    // a non-scrollable hidden ancestor (e.g. a masked pane) detaches the
    // trigger just the same. (The scrollable-ancestor pin above cannot
    // see a walk that only matched auto/scroll.)
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [['a', 'Alpha'], ['b', 'Beta'], ['c', 'Gamma']];
    await act(async () => {
      render(
        <div style={{ overflowY: 'hidden', overflowX: 'hidden' }}>
          <Dropdown label="Test" value="a" options={options} onChange={onChange} />
        </div>,
      );
    });
    const combo = screen.getByRole('combobox', { name: 'Test' }) as HTMLButtonElement;
    const container = combo.parentElement!.parentElement! as HTMLElement;
    expect(getComputedStyle(container).overflowY).toBe('hidden');
    expect(getComputedStyle(container).overflowX).toBe('hidden');
    combo.focus();
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    const rect = (top: number, left = 0) => ({
      x: left, y: top, left, right: left + 120, top, bottom: top + 32, width: 120, height: 32,
      toJSON() { return {}; },
    }) as DOMRect;
    // Hidden container's clip window y 100..300, x 0..400.
    container.getBoundingClientRect = () => ({ ...rect(100), bottom: 300, height: 200, width: 400, right: 400 }) as DOMRect;
    // Trigger INSIDE the hidden clip: stays open across placement passes.
    combo.getBoundingClientRect = () => rect(150);
    await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    // Trigger fully ABOVE the hidden clip (still inside the window
    // viewport): the placement loop closes it — no scroll event exists
    // for a non-scrollable container, so this also pins that the
    // every-frame placement pass (not just scroll handlers) applies clips.
    combo.getBoundingClientRect = () => rect(10);
    await vi.waitFor(() => expect(screen.queryByRole('listbox')).toBeNull());
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    expect(onChange).not.toHaveBeenCalled();
  });

  it('closes when the trigger becomes hidden or inert (self or ancestor), and on zero-size only after a real measurement', async () => {
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [['a', 'Alpha'], ['b', 'Beta'], ['c', 'Gamma']];
    await act(async () => {
      render(<div data-testid="dd-wrap"><Dropdown label="Test" value="a" options={options} onChange={onChange} /></div>);
    });
    const combo = screen.getByRole('combobox', { name: 'Test' }) as HTMLButtonElement;
    const wrap = screen.getByTestId('dd-wrap') as HTMLElement;
    const rect = (top: number) => ({
      x: 0, y: top, left: 0, right: 120, top, bottom: top + 32, width: 120, height: 32,
      toJSON() { return {}; },
    }) as DOMRect;
    const zeroRect = () => ({ x: 0, y: 0, left: 0, right: 0, top: 0, bottom: 0, width: 0, height: 0, toJSON() { return {}; } }) as DOMRect;
    const scrollPass = async () => {
      await act(async () => { window.dispatchEvent(new Event('scroll')); });
      await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    };
    const openMenu = async () => {
      combo.focus();
      await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
      expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
      expect(combo.getAttribute('aria-expanded')).toBe('true');
    };
    const expectClosed = async () => {
      await vi.waitFor(() => expect(screen.queryByRole('listbox')).toBeNull());
      expect(combo.getAttribute('aria-expanded')).toBe('false');
      expect(onChange).not.toHaveBeenCalled();
    };

    // Measure a real (non-zero) rect first so later zero-size legs are
    // "after measured", not "never laid out".
    combo.getBoundingClientRect = () => rect(10);
    await openMenu();
    await scrollPass();
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();

    // visibility:hidden on the trigger itself closes (placement pass).
    combo.style.visibility = 'hidden';
    await scrollPass();
    await expectClosed();
    combo.style.visibility = '';
    await openMenu();

    // display:none on the trigger itself closes.
    combo.style.display = 'none';
    await scrollPass();
    await expectClosed();
    combo.style.display = '';
    await openMenu();

    // display:none on an ANCESTOR closes (the menu is anchored to a
    // trigger inside a hidden subtree).
    wrap.style.display = 'none';
    await scrollPass();
    await expectClosed();
    wrap.style.display = '';
    await openMenu();

    // An inert ancestor closes.
    wrap.setAttribute('inert', '');
    await scrollPass();
    await expectClosed();
    wrap.removeAttribute('inert');
    await openMenu();

    // Inert on the trigger ITSELF closes (the placement pass checks the
    // trigger's own inert flag/attribute, not only ancestors').
    combo.setAttribute('inert', '');
    await scrollPass();
    await expectClosed();
    combo.removeAttribute('inert');
    await openMenu();

    // Zero-size AFTER a real measurement closes (the trigger collapsed
    // without a display change).
    combo.getBoundingClientRect = () => zeroRect();
    await scrollPass();
    await expectClosed();

    // Zero-size BEFORE any measurement does not: a fresh dropdown in a
    // no-layout environment (jsdom's own 0x0 rect) stays open.
    cleanup();
    await act(async () => { render(<Dropdown label="Test" value="a" options={options} onChange={onChange} />); });
    const freshCombo = screen.getByRole('combobox', { name: 'Test' }) as HTMLButtonElement;
    freshCombo.focus();
    await act(async () => { fireEvent.keyDown(freshCombo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(freshCombo.getAttribute('aria-expanded')).toBe('true');
  });

  it('passes disabled through while saving: trigger inert and no change emitted', async () => {
    invokeMock.mockResolvedValue(twoGpus);
    const onChange = vi.fn();
    await act(async () => { render(<GpuPicker value="auto" onChange={onChange} disabled />); });
    const combo = screen.getByRole('combobox', { name: 'Graphics card' }) as HTMLButtonElement;
    expect(combo.disabled).toBe(true);
    await act(async () => { fireEvent.click(combo); });
    expect(onChange).not.toHaveBeenCalled();
    // Not merely "no change": the listbox must never appear and the trigger
    // must report collapsed to assistive tech.
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(combo.getAttribute('aria-expanded')).toBe('false');
  });

  it('round-35: settle-refocus — a GPU save disabling then re-enabling the picker hands focus BACK to the trigger (not stranded on <body>)', async () => {
    invokeMock.mockResolvedValue(twoGpus);
    const onChange = vi.fn();
    const { rerender } = render(<GpuPicker value="auto" onChange={onChange} />);
    const combo = screen.getByRole('combobox', { name: 'Graphics card' }) as HTMLButtonElement;
    await act(async () => { combo.focus(); });
    expect(document.activeElement).toBe(combo);
    // The save disables the trigger. jsdom KEEPS focus on the now-disabled
    // button (asserted precondition), so replay the real-browser drop
    // exactly as localImport does: temporarily un-disable, blur (no
    // focusin — a body.focus() would trip the away-tracker and cancel the
    // very recovery under test), then restore the disabled attribute.
    await act(async () => { rerender(<GpuPicker value="auto" onChange={onChange} disabled />); });
    expect(combo.disabled).toBe(true);
    expect(document.activeElement).toBe(combo);
    document.body.tabIndex = -1;
    try {
      await act(async () => {
        combo.removeAttribute('disabled');
        combo.blur();
        combo.setAttribute('disabled', '');
      });
      expect(document.activeElement).toBe(document.body);
    } finally {
      document.body.removeAttribute('tabindex');
    }
    // Re-enable on settle: the recorded trigger focus is handed back.
    await act(async () => { rerender(<GpuPicker value="auto" onChange={onChange} disabled={false} />); });
    await waitFor(() => expect(document.activeElement).toBe(combo));
    expect(document.activeElement).not.toBe(document.body);
  });

  it('Escape closes the dropdown at window capture before a document-capture competitor sees it', async () => {
    invokeMock.mockResolvedValue(twoGpus);
    const onChange = vi.fn();
    await act(async () => { render(<GpuPicker value="auto" onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Graphics card' });
    combo.focus();
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Graphics card' })).toBeTruthy();
    const competitor = vi.fn((e: KeyboardEvent) => { e.stopPropagation(); });
    document.addEventListener('keydown', competitor, true);
    try {
      await act(async () => { fireEvent.keyDown(combo, { key: 'Escape' }); });
      expect(screen.queryByRole('listbox')).toBeNull();
      expect(competitor).not.toHaveBeenCalled();
      expect(onChange).not.toHaveBeenCalled();
    } finally {
      document.removeEventListener('keydown', competitor, true);
    }
  });

  it('Escape precedence with the competitor registered BEFORE open: the capture-phase close still wins', async () => {
    // Twin of the leg above (round-23 #95): there the competitor
    // registers AFTER the dropdown opened, so registration order alone
    // could explain the dropdown running first. Here the document-
    // capture competitor is registered BEFORE the dropdown ever opens
    // (its capture handler therefore sits earlier at the capture
    // node); opening happens by CLICK so the competitor's
    // stopPropagation cannot block the keyboard-open path. Escape must
    // still close the dropdown — the layer's capture handler runs at
    // the capture node (stopPropagation from a same-node listener does
    // not shield it) and stops the event before the trigger handler.
    // Deleting that capture handler leaves the listbox open (the
    // competitor's stopPropagation keeps the trigger's own Escape
    // branch from ever seeing the key).
    invokeMock.mockResolvedValue(twoGpus);
    const onChange = vi.fn();
    const competitor = vi.fn((e: KeyboardEvent) => { e.stopPropagation(); });
    document.addEventListener('keydown', competitor, true);
    try {
      await act(async () => { render(<GpuPicker value="auto" onChange={onChange} />); });
      const combo = screen.getByRole('combobox', { name: 'Graphics card' });
      combo.focus();
      await act(async () => { fireEvent.click(combo); });
      expect(screen.getByRole('listbox', { name: 'Graphics card' })).toBeTruthy();
      await act(async () => { fireEvent.keyDown(combo, { key: 'Escape' }); });
      expect(screen.queryByRole('listbox'), 'dropdown capture handler closes despite the earlier-registered competitor').toBeNull();
      expect(combo.getAttribute('aria-expanded')).toBe('false');
      expect(onChange).not.toHaveBeenCalled();
    } finally {
      document.removeEventListener('keydown', competitor, true);
    }
  });

  it('Escape layer competition via the REAL escape stack: two newer layers own Escape until both pop', async () => {
    // Not a synthetic competitor listener: push two REAL layers onto the
    // shared stack above the open dropdown's layer. Escape must close
    // nothing while either newer layer is on top; popping one still
    // leaves the other on top; only when the dropdown is top again does
    // Escape close it.
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [['a', 'Alpha'], ['b', 'Beta']];
    await act(async () => { render(<Dropdown label="Test" value="a" options={options} onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Test' });
    combo.focus();
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    const layer1 = pushEscapeLayer();
    const layer2 = pushEscapeLayer();
    try {
      await act(async () => { fireEvent.keyDown(combo, { key: 'Escape' }); });
      expect(screen.getByRole('listbox', { name: 'Test' }), 'top layer (layer2) owns Escape').toBeTruthy();
      popEscapeLayer(layer2);
      await act(async () => { fireEvent.keyDown(combo, { key: 'Escape' }); });
      expect(screen.getByRole('listbox', { name: 'Test' }), 'layer1 still on top').toBeTruthy();
      popEscapeLayer(layer1);
      await act(async () => { fireEvent.keyDown(combo, { key: 'Escape' }); });
      expect(screen.queryByRole('listbox'), 'dropdown top again: Escape closes it').toBeNull();
      expect(onChange).not.toHaveBeenCalled();
    } finally {
      popEscapeLayer(layer2);
      popEscapeLayer(layer1);
    }
  });

  it('outside pointerdown and outside focusin each dismiss the open dropdown; inside pointerdown does not', async () => {
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [['a', 'Alpha'], ['b', 'Beta']];
    render(<><Dropdown label="Test" value="a" options={options} onChange={onChange} /><button type="button">Outside</button></>);
    const combo = screen.getByRole('combobox', { name: 'Test' });
    const outside = screen.getByRole('button', { name: 'Outside' });
    combo.focus();
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    // Inside pointerdown (on a menu option): the contains() guard keeps the
    // menu open for the ensuing click — dismissal is for truly-outside acts.
    // A real press lands on the option's label-span descendant, so drive
    // BOTH the pointerdown and the activating click there.
    const firstOptionSpan = screen.getAllByRole('option')[0].querySelector('span')!;
    expect(firstOptionSpan).toBeTruthy();
    expect(firstOptionSpan).not.toBe(screen.getAllByRole('option')[0]);
    await act(async () => { fireEvent.pointerDown(firstOptionSpan); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    await act(async () => { fireEvent.click(firstOptionSpan); });
    // Activated (choose ran: menu closed, focus back on the trigger);
    // onChange stays silent only because 'a' is already the value.
    expect(onChange).not.toHaveBeenCalled();
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(document.activeElement).toBe(combo);
    onChange.mockClear();
    // Reopen for the outside-pointerdown phase below.
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    // Outside pointerdown: plain dismiss, no change emitted.
    await act(async () => { fireEvent.pointerDown(outside); });
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    expect(onChange).not.toHaveBeenCalled();
    // Reopen, then outside FOCUSIN (tabbing/clicking into another control
    // without a pointerdown reaching document): also dismisses.
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    await act(async () => { fireEvent.focusIn(outside); });
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    expect(onChange).not.toHaveBeenCalled();
  });

  it('closes an open dropdown when it becomes disabled mid-open (no change emitted)', async () => {
    const onChange = vi.fn();
    const three: Array<readonly [string, string]> = [['a', 'Alpha'], ['b', 'Beta'], ['c', 'Gamma']];
    const { rerender } = render(<Dropdown label="Test" value="a" options={three} onChange={onChange} />);
    const combo = screen.getByRole('combobox', { name: 'Test' }) as HTMLButtonElement;
    combo.focus();
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(combo.getAttribute('aria-expanded')).toBe('true');
    await act(async () => { rerender(<Dropdown label="Test" value="a" options={three} onChange={onChange} disabled />); });
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    expect(combo.disabled).toBe(true);
    expect(onChange).not.toHaveBeenCalled();
  });

  it('ArrowDown and ArrowUp both OPEN at a MIDDLE selected option (seeding is the selection, not movement or an end clamp)', async () => {
    const onChange = vi.fn();
    const three: Array<readonly [string, string]> = [['a', 'Alpha'], ['b', 'Beta'], ['c', 'Gamma']];
    await act(async () => { render(<Dropdown label="Test" value="b" options={three} onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Test' });
    combo.focus();
    const highlighted = () => screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'));
    // Closed + ArrowDown: opens seeded at the SELECTED middle option (1) —
    // not moved to 2, not clamped to first/last.
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(highlighted()).toBe(1);
    expect(combo.getAttribute('aria-activedescendant')).toBe(screen.getAllByRole('option')[1].id);
    // Open + ArrowDown now moves (1 -> 2); Escape closes.
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(highlighted()).toBe(2);
    await act(async () => { fireEvent.keyDown(combo, { key: 'Escape' }); });
    expect(screen.queryByRole('listbox')).toBeNull();
    // Closed + ArrowUp: also OPENS AT the selected middle (1) — a
    // move-from-selection-on-open bug would land on 0 here (and the
    // last-index selected case in the ArrowUp test below cannot
    // distinguish seeding from clamping).
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowUp' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(highlighted()).toBe(1);
    expect(combo.getAttribute('aria-activedescendant')).toBe(screen.getAllByRole('option')[1].id);
    // Open + ArrowUp moves up (1 -> 0).
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowUp' }); });
    expect(highlighted()).toBe(0);
    expect(onChange).not.toHaveBeenCalled();
  });

  it('keyboard-open with selected<0 (value absent from options): ArrowDown seeds FIRST, ArrowUp seeds LAST, Enter chooses the seeded row', async () => {
    // The Dropdown-level selected<0 seeding branch (a legacy/sentinel
    // value with no matching option key): Down opens at index 0, Up at
    // the last index — neither seeds at 0 unconditionally nor at a
    // clamped stale active. Enter then chooses the SEEDED row.
    const onChange = vi.fn();
    const three: Array<readonly [string, string]> = [['a', 'Alpha'], ['b', 'Beta'], ['c', 'Gamma']];
    await act(async () => { render(<Dropdown label="Test" value="integrated" options={three} onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Test' });
    combo.focus();
    const highlighted = () => screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'));
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(highlighted()).toBe(0);
    expect(combo.getAttribute('aria-activedescendant')).toBe(screen.getAllByRole('option')[0].id);
    await act(async () => { fireEvent.keyDown(combo, { key: 'Enter' }); });
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange).toHaveBeenCalledWith('a');
    onChange.mockClear();
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowUp' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(highlighted()).toBe(2);
    expect(combo.getAttribute('aria-activedescendant')).toBe(screen.getAllByRole('option')[2].id);
    await act(async () => { fireEvent.keyDown(combo, { key: 'Enter' }); });
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange).toHaveBeenCalledWith('c');
  });

  it('GpuPicker keyboard-open on the LOADING sentinel / legacy value: seeded on the sentinel row, Enter is a no-op choice (no spurious change)', async () => {
    // While the adapter list has not landed, GpuPicker pushes a sentinel
    // option for the saved value ('adapter:Old GPU (loading…)' or the
    // legacy 'integrated (loading…)'). Keyboard-open seeds on that
    // sentinel (the Dropdown value), and Enter choosing it emits NO
    // change — the picker already holds that (unconfirmed) value.
    invokeMock.mockImplementation(() => new Promise(() => {}));
    for (const [value, label] of [
      ['adapter:Old GPU', 'Old GPU (loading…)'],
      ['integrated', 'integrated (loading…)'],
    ] as const) {
      const onChange = vi.fn();
      await act(async () => { render(<GpuPicker value={value} onChange={onChange} />); });
      const combo = screen.getByRole('combobox', { name: 'Graphics card' });
      expect(combo.textContent, value).toContain(label);
      combo.focus();
      await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
      const sentinel = screen.getByRole('option', { name: label });
      expect(sentinel.className, value).toContain('is-highlighted');
      expect(combo.getAttribute('aria-activedescendant'), value).toBe(sentinel.id);
      await act(async () => { fireEvent.keyDown(combo, { key: 'Enter' }); });
      expect(onChange, value).not.toHaveBeenCalled();
      expect(screen.queryByRole('listbox')).toBeNull();
      cleanup();
    }
  });

  it('ArrowUp opens at the selected GPU and moves up; Home/End jump to the ends', async () => {
    invokeMock.mockResolvedValue(twoGpus);
    const onChange = vi.fn();
    await act(async () => { render(<GpuPicker value="auto" onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Graphics card' });
    combo.focus();
    const highlighted = () => screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'));
    // ArrowUp opens (active/enabled at selected = NVIDIA idx 1) then moves up.
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowUp' }); });
    expect(highlighted()).toBe(1);
    // On open via ArrowUp the active descendant is the selected option.
    expect(combo.getAttribute('aria-activedescendant')).toBe(screen.getAllByRole('option')[1].id);
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowUp' }); });
    expect(highlighted()).toBe(0);
    expect(combo.getAttribute('aria-activedescendant')).toBe(screen.getAllByRole('option')[0].id);
    await act(async () => { fireEvent.keyDown(combo, { key: 'End' }); });
    expect(highlighted()).toBe(1);
    await act(async () => { fireEvent.keyDown(combo, { key: 'Home' }); });
    expect(highlighted()).toBe(0);
    await act(async () => { fireEvent.keyDown(combo, { key: 'Enter' }); });
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange).toHaveBeenCalledWith('adapter:AMD Radeon(TM) Graphics');
  });

  it('type-ahead jumps to the matching GPU label', async () => {
    invokeMock.mockResolvedValue(twoGpus);
    const onChange = vi.fn();
    await act(async () => { render(<GpuPicker value="adapter:AMD Radeon(TM) Graphics" onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Graphics card' });
    combo.focus();
    await act(async () => { fireEvent.keyDown(combo, { key: 'n' }); });
    expect(screen.getByRole('listbox', { name: 'Graphics card' })).toBeTruthy();
    const highlighted = screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'));
    expect(highlighted).toBe(1);
    // Type-ahead is KEYBOARD-driven: the listbox carries the keyboard-active
    // flag (the stationary-pointer guard's suppression signal) after the
    // jump — a type-ahead that forgot to set it would leave hover painting
    // free to steal the jumped-to option.
    expect(screen.getByRole('listbox', { name: 'Graphics card' }).getAttribute('data-keyboard-active')).toBe('true');
    await act(async () => { fireEvent.keyDown(combo, { key: 'Enter' }); });
    expect(onChange).toHaveBeenCalledWith('auto');
    // Mouse-open CLEARS the flag: close, reopen by clicking the trigger,
    // and the listbox must carry no data-keyboard-active (mouse-seeded
    // highlight = the selected option, AMD at index 0).
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    expect(screen.getByRole('listbox', { name: 'Graphics card' }).getAttribute('data-keyboard-active')).toBe('true');
    await act(async () => { fireEvent.keyDown(combo, { key: 'Escape' }); });
    expect(screen.queryByRole('listbox')).toBeNull();
    await act(async () => { fireEvent.click(combo); });
    expect(screen.getByRole('listbox', { name: 'Graphics card' }).getAttribute('data-keyboard-active')).toBeNull();
    expect(screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'))).toBe(0);
  });

  it('clamps the active option when the option list shrinks under it', async () => {
    const onChange = vi.fn();
    const three: Array<readonly [string, string]> = [['a', 'Alpha'], ['b', 'Beta'], ['c', 'Gamma']];
    const { rerender } = render(<Dropdown label="Test" value="a" options={three} onChange={onChange} />);
    const combo = screen.getByRole('combobox', { name: 'Test' });
    combo.focus();
    await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
    await act(async () => { fireEvent.keyDown(combo, { key: 'End' }); });
    expect(screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'))).toBe(2);
    // Shrink to two options: the active index must clamp instead of pointing past the end.
    await act(async () => { rerender(<Dropdown label="Test" value="a" options={three.slice(0, 2)} onChange={onChange} />); });
    expect(screen.getAllByRole('option')).toHaveLength(2);
    await vi.waitFor(() => expect(screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'))).toBe(1));
    await act(async () => { fireEvent.keyDown(combo, { key: 'Enter' }); });
    expect(onChange).toHaveBeenCalledWith('b');
  });

  it('tracks the active option by VALUE across insert/remove/reorder before it: Enter chooses the tracked option, not the index', async () => {
    // Active = Gamma (index 2). Each leg mutates the list BEFORE the
    // active row while the menu stays open; a pure-index highlight would
    // silently point at a different option and Enter would choose it.
    const base: Array<readonly [string, string]> = [['a', 'Alpha'], ['b', 'Beta'], ['c', 'Gamma']];
    const highlightedText = () => screen.getAllByRole('option').find((o) => o.className.includes('is-highlighted'))?.textContent;
    const legs: Array<{ name: string; mutated: Array<readonly [string, string]> }> = [
      { name: 'insert before active', mutated: [['x', 'Xray'], ['a', 'Alpha'], ['b', 'Beta'], ['c', 'Gamma']] },
      { name: 'remove before active', mutated: [['b', 'Beta'], ['c', 'Gamma']] },
      { name: 'reorder before active', mutated: [['b', 'Beta'], ['a', 'Alpha'], ['c', 'Gamma']] },
    ];
    for (const leg of legs) {
      const onChange = vi.fn();
      const { rerender } = render(<Dropdown label="Test" value="a" options={base} onChange={onChange} />);
      const combo = screen.getByRole('combobox', { name: 'Test' });
      combo.focus();
      await act(async () => { fireEvent.keyDown(combo, { key: 'ArrowDown' }); });
      await act(async () => { fireEvent.keyDown(combo, { key: 'End' }); });
      expect(highlightedText(), leg.name).toBe('Gamma');
      await act(async () => { rerender(<Dropdown label="Test" value="a" options={leg.mutated} onChange={onChange} />); });
      // The highlight followed Gamma to its new index…
      await vi.waitFor(() => expect(highlightedText(), leg.name).toBe('Gamma'));
      expect(combo.getAttribute('aria-activedescendant'), leg.name)
        .toBe(screen.getAllByRole('option').find((o) => o.textContent === 'Gamma')!.id);
      // …and Enter chooses Gamma ('c'), not whichever option now sits at
      // the stale index 2.
      await act(async () => { fireEvent.keyDown(combo, { key: 'Enter' }); });
      expect(onChange, leg.name).toHaveBeenCalledTimes(1);
      expect(onChange, leg.name).toHaveBeenCalledWith('c');
      cleanup();
    }
  });

  it('says a one-GPU Mac always uses its GPU', async () => {
    invokeMock.mockResolvedValue([{ name: 'Apple M3 Max', kind: 'integrated', inUse: true, recommended: true }]);
    await act(async () => { render(<GpuPicker value="auto" onChange={vi.fn()} />); });
    expect(screen.getByText(/This computer has one GPU/)).toBeTruthy();
    expect(screen.getByRole('combobox', { name: 'Graphics card' }).textContent).toContain('Apple M3 Max (integrated)');
  });

  it('round-34: SettingsView HOST wiring — picking a GPU through the real view calls updateSettings({renderGpu}) and persists', async () => {
    // The legs above drive GpuPicker with a vi.fn() onChange — they
    // cannot see the host wiring (`<GpuPicker value={settings.renderGpu}
    // onChange={(next) => void updateSettings({ renderGpu: next })} />`)
    // break. Render the REAL SettingsView against a settings backend:
    // the pick must reach settings_update AND land in the store via the
    // updateSettings verification read.
    const initial = useAppStore.getState();
    const seedSettings = {
      rotationIntervalSeconds: 1800, transitionType: 'crossfade', transitionDurationSeconds: 1,
      skipMismatchedOrientation: true, defaultFitMode: 'fill', exhaustionAutoReset: true,
      maxPhotoCacheBytes: 2 * 1024 * 1024, fpsCap: 60, qualityPreset: 'high',
      pauseOnFullscreen: true, pauseOnMaximized: false, batteryPolicy: 'pause_animations',
      launchAtLogin: false, syncLockScreen: false, multiMonitorMode: 'independent',
      nextHotkey: 'CmdOrCtrl+Alt+Right', pauseHotkey: 'CmdOrCtrl+Alt+P', renderGpu: 'auto',
      adjustWindowsColor: true, photoDownloadsPerDay: 48,
      photoShowTime: false, photoShowAlbum: false, photoShowExif: false, photoCaptionByMonitor: {}, photoSchemeColor: '',
    } as unknown as Record<string, unknown>;
    let backendSettings: Record<string, unknown> = structuredClone(seedSettings);
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'gpu_list_adapters') return twoGpus;
      if (cmd === 'settings_update') {
        backendSettings = { ...backendSettings, ...((args as { settings?: Record<string, unknown> })?.settings ?? {}) };
        return null;
      }
      if (cmd === 'settings_get') return structuredClone(backendSettings);
      return null;
    });
    useAppStore.setState({ settings: structuredClone(seedSettings) as never });
    try {
      await act(async () => { render(<SettingsView />); });
      const combo = await screen.findByRole('combobox', { name: 'Graphics card' });
      await act(async () => { fireEvent.click(combo); });
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name: 'AMD Radeon(TM) Graphics (integrated)' })); });
      await waitFor(() => expect(useAppStore.getState().settings?.renderGpu).toBe('adapter:AMD Radeon(TM) Graphics'));
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'settings_update')).toEqual(
        expect.arrayContaining([['settings_update', { settings: { renderGpu: 'adapter:AMD Radeon(TM) Graphics' } }]]),
      );
      expect(backendSettings.renderGpu).toBe('adapter:AMD Radeon(TM) Graphics');
      expect(screen.getByRole('combobox', { name: 'Graphics card' }).textContent).toContain('AMD Radeon(TM) Graphics');
      // Round-35 HOST-disabled leg: during a backup import the SettingsView
      // host gates the picker via controlsDisabled (backupBusy) — the
      // combo is disabled, opens nothing, and writes nothing to settings.
      const updatesBeforeBusy = invokeMock.mock.calls.filter(([cmd]) => cmd === 'settings_update').length;
      try {
        await act(async () => { setSettingsBusy({ backupAction: 'import' }); });
        const busyCombo = screen.getByRole('combobox', { name: 'Graphics card' }) as HTMLButtonElement;
        expect(busyCombo.disabled).toBe(true);
        await act(async () => { fireEvent.click(busyCombo); });
        expect(screen.queryByRole('listbox')).toBeNull();
        expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'settings_update')).toHaveLength(updatesBeforeBusy);
        expect(backendSettings.renderGpu).toBe('adapter:AMD Radeon(TM) Graphics');
      } finally {
        await act(async () => { setSettingsBusy({ backupAction: null }); });
      }
      expect((screen.getByRole('combobox', { name: 'Graphics card' }) as HTMLButtonElement).disabled).toBe(false);
    } finally {
      useAppStore.setState(initial, true);
    }
  });

  it('round-42 #96: non-array success — a non-array gpu_list_adapters resolution is retried (not landed, not loadFailed), then a valid list lands and is judged', async () => {
    vi.useFakeTimers();
    try {
      // First resolution is a SUCCESS with a non-array payload (plugin
      // drift): it must behave like the empty-success retry path — the
      // saved adapter keeps its "(loading…)" suffix (never "(not found)"
      // or "(couldn't load list)"), and the backoff retry later lands
      // the real list.
      let calls = 0;
      invokeMock.mockImplementation(async () => {
        calls += 1;
        return calls === 1 ? { unexpected: 'shape42' } : twoGpus;
      });
      await act(async () => { render(<GpuPicker value="adapter:NVIDIA GeForce RTX 4080" onChange={vi.fn()} />); });
      await act(async () => {});
      expect(calls).toBe(1);
      const combo1 = screen.getByRole('combobox', { name: 'Graphics card' });
      expect(combo1.textContent).toContain('(loading…)');
      expect(combo1.textContent).not.toContain('(not found)');
      expect(combo1.textContent).not.toContain("couldn't load");
      expect(screen.queryByRole('status')?.textContent ?? '').not.toContain("couldn't load");
      // Backoff retry (500ms first step) re-loads and lands the real list.
      // (advanceTimersByTimeAsync, not waitFor — waitFor polls on the
      // faked clock and would never fire.)
      await act(async () => { await vi.advanceTimersByTimeAsync(500); });
      await act(async () => {});
      expect(calls).toBeGreaterThanOrEqual(2);
      expect(screen.getByRole('combobox', { name: 'Graphics card' }).textContent)
        .toContain('NVIDIA GeForce RTX 4080 (dedicated, recommended)');
      expect(screen.getByRole('status').textContent).toBe('In use: NVIDIA GeForce RTX 4080');
    } finally {
      vi.useRealTimers();
    }
  });

  it('round-45 #96: hostile adapter entries — null/primitive/non-string-name/throwing-getter entries never crash the picker; usable entries survive, bogus kind reads "other" (never "undefined")', async () => {
    const throwingName: Record<string, unknown> = { kind: 'dedicated' };
    Object.defineProperty(throwingName, 'name', {
      configurable: true, enumerable: true,
      get() { throw new Error('adapter name getter exploded96'); },
    });
    const throwingKind: Record<string, unknown> = { name: 'KindBoom GPU' };
    Object.defineProperty(throwingKind, 'kind', {
      configurable: true, enumerable: true,
      get() { throw new Error('adapter kind getter exploded96'); },
    });
    invokeMock.mockResolvedValue([
      null,
      42,
      'string-entry',
      {},
      { name: 123, kind: 'dedicated' },
      throwingName,
      throwingKind,
      { name: 'Bogus Kind GPU', kind: 'weird-kind', inUse: false, recommended: false },
      { name: 'Good Integrated', kind: 'integrated', inUse: true, recommended: true },
      { name: 'Plain Dedicated', kind: 'dedicated', inUse: false, recommended: false },
    ]);
    const onChange = vi.fn();
    await act(async () => { render(<GpuPicker value="auto" onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Graphics card' });
    // The recommended usable entry still drives 'auto' + the in-use line.
    expect(combo.textContent).toContain('Good Integrated (integrated, recommended)');
    expect(screen.getByRole('status').textContent).toBe('In use: Good Integrated');
    await act(async () => { fireEvent.click(combo); });
    const options = screen.getAllByRole('option').map((o) => o.textContent ?? '');
    // Usable entries survive with correct labels; bogus kind falls back
    // to 'other' — never the literal text 'undefined'.
    expect(options).toContain('Good Integrated (integrated, recommended)');
    expect(options).toContain('Plain Dedicated (dedicated)');
    expect(options).toContain('Bogus Kind GPU (other)');
    expect(options.join(' ')).not.toContain('undefined');
    // Hostile non-usable entries are absent entirely.
    expect(options.join(' ')).not.toContain('123');
    // The throwing-kind entry: PRESENT with an exact '(other)' label —
    // never a crash, never '(undefined)', and never silently skipped
    // (the previous filter-loop passed vacuously when the entry was
    // absent entirely; the exact toContain pin fails on absence).
    expect(options).toContain('KindBoom GPU (other)');
    // Picking the bogus-kind GPU emits its adapter key.
    await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Bogus Kind GPU (other)' })); });
    expect(onChange).toHaveBeenCalledWith('adapter:Bogus Kind GPU');
    // Round-47 #96: the KindBoom entry is not merely present — it is
    // PICKABLE and emits its adapter key like any usable entry.
    const combo2 = screen.getByRole('combobox', { name: 'Graphics card' });
    await act(async () => { fireEvent.click(combo2); });
    expect(screen.getAllByRole('option').map((o) => o.textContent ?? '')).toContain('KindBoom GPU (other)');
    await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'KindBoom GPU (other)' })); });
    expect(onChange).toHaveBeenCalledWith('adapter:KindBoom GPU');
    expect(onChange).toHaveBeenCalledTimes(2);
  });

  it('round-47 #96: THROWING inUse / recommended getters — each degrades per-field to false (recommended mapping falls through; in-use line falls to the next usable entry), picker never crashes', async () => {
    const throwingRecommended: Record<string, unknown> = { name: 'RecBoom GPU', kind: 'dedicated', inUse: false };
    Object.defineProperty(throwingRecommended, 'recommended', {
      configurable: true, enumerable: true,
      get() { throw new Error('recommended getter exploded47'); },
    });
    const throwingInUse: Record<string, unknown> = { name: 'UseBoom GPU', kind: 'integrated', recommended: true };
    Object.defineProperty(throwingInUse, 'inUse', {
      configurable: true, enumerable: true,
      get() { throw new Error('inUse getter exploded47'); },
    });
    invokeMock.mockResolvedValue([
      throwingRecommended,
      throwingInUse,
      { name: 'Plain GPU', kind: 'dedicated', inUse: true, recommended: false },
    ]);
    const onChange = vi.fn();
    await act(async () => { render(<GpuPicker value="auto" onChange={onChange} />); });
    const combo = screen.getByRole('combobox', { name: 'Graphics card' });
    // Auto follows the genuinely-recommended UseBoom entry (its inUse
    // throw does not affect the recommended derivation), and the
    // throwing-recommended entry carries NO ', recommended' suffix.
    expect(combo.textContent).toContain('UseBoom GPU (integrated, recommended)');
    // In-use line: UseBoom reads false (throwing getter), so the next
    // usable in-use entry (Plain) drives the status line.
    expect(screen.getByRole('status').textContent).toBe('In use: Plain GPU');
    await act(async () => { fireEvent.click(combo); });
    const options = screen.getAllByRole('option').map((o) => o.textContent ?? '');
    expect(options).toContain('RecBoom GPU (dedicated)');
    expect(options).toContain('UseBoom GPU (integrated, recommended)');
    expect(options).toContain('Plain GPU (dedicated)');
    expect(options.join(' ')).not.toContain('RecBoom GPU (dedicated, recommended)');
    // Picking the throwing-recommended entry still emits its key.
    await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'RecBoom GPU (dedicated)' })); });
    expect(onChange).toHaveBeenCalledWith('adapter:RecBoom GPU');
  });

  it('round-47 #96: throwing-recommended FALLBACK mapping — when the only recommended read throws, auto falls back to the first integrated usable entry', async () => {
    const throwingRecommended: Record<string, unknown> = { name: 'RecBoom Integrated', kind: 'integrated', inUse: false };
    Object.defineProperty(throwingRecommended, 'recommended', {
      configurable: true, enumerable: true,
      get() { throw new Error('recommended getter exploded47b'); },
    });
    invokeMock.mockResolvedValue([
      { name: 'Dedicated First', kind: 'dedicated', inUse: false, recommended: false },
      throwingRecommended,
    ]);
    await act(async () => { render(<GpuPicker value="auto" onChange={vi.fn()} />); });
    const combo = screen.getByRole('combobox', { name: 'Graphics card' });
    // No usable recommended flag → integrated fallback drives auto, and
    // that entry carries the ', recommended' suffix as the mapped one.
    expect(combo.textContent).toContain('RecBoom Integrated (integrated, recommended)');
  });

  it('round-47 #96: type-ahead EXACTLY-650ms boundary — at exactly 650ms the window has EXPIRED (strict <): the next letter starts FRESH (a <= mutant would accumulate)', async () => {
    vi.useFakeTimers();
    try {
      const onChange = vi.fn();
      const options: Array<readonly [string, string]> = [
        ['alpine', 'Alpine'], ['apple', 'Apple'], ['beta', 'Beta'],
      ];
      await act(async () => { render(<Dropdown label="Test" value="beta" options={options} onChange={onChange} />); });
      const combo = screen.getByRole('combobox', { name: 'Test' });
      combo.focus();
      const highlighted = () => screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'));
      await act(async () => { fireEvent.keyDown(combo, { key: 'a' }); });
      expect(highlighted()).toBe(0); // Alpine via fresh 'a'
      // EXACTLY 650ms later: `now - time < 650` is false → 'p' starts a
      // FRESH search. No option starts with 'p', so the highlight stays
      // on Alpine. A <=650 mutant would accumulate 'ap' → Apple (1).
      await act(async () => { await vi.advanceTimersByTimeAsync(650); });
      await act(async () => { fireEvent.keyDown(combo, { key: 'p' }); });
      expect(highlighted()).toBe(0); // fresh 'p' matched nothing; Alpine stands
      // Sanity twin inside the window: 'a' now (fresh 'p' recorded at
      // T=650; +649ms) accumulates to 'pa'... also no match — instead
      // verify the OTHER boundary from the recorded fresh 'p': a 'b' at
      // +649ms must ACCUMULATE onto 'p' (→ 'pb', no match, stays), while
      // at +651ms from that keystroke a fresh 'b' lands on Beta.
      await act(async () => { await vi.advanceTimersByTimeAsync(649); });
      await act(async () => { fireEvent.keyDown(combo, { key: 'b' }); });
      expect(highlighted()).toBe(0); // accumulated 'pb' matched nothing
      await act(async () => { await vi.advanceTimersByTimeAsync(651); });
      await act(async () => { fireEvent.keyDown(combo, { key: 'b' }); });
      expect(highlighted()).toBe(2); // fresh 'b' → Beta
    } finally {
      vi.useRealTimers();
    }
  });

  it('round-48 #96: gpuPicker away-CANCEL leg — an outside pointerdown during the disabled window cancels the settle reclaim (focus stays away); the no-away twin reclaims', async () => {
    invokeMock.mockResolvedValue(twoGpus);
    const onChange = vi.fn();
    const { rerender } = render(<GpuPicker value="auto" onChange={onChange} />);
    const combo = () => screen.getByRole('combobox', { name: 'Graphics card' }) as HTMLButtonElement;
    await act(async () => { combo().focus(); });
    expect(document.activeElement).toBe(combo());
    document.body.tabIndex = -1;
    const away = document.createElement('button');
    away.textContent = 'Away48';
    document.body.appendChild(away);
    try {
      // Disable (save in flight) and replay the browser focus drop.
      await act(async () => { rerender(<GpuPicker value="auto" onChange={onChange} disabled />); });
      expect(combo().disabled).toBe(true);
      await act(async () => {
        combo().removeAttribute('disabled');
        combo().blur();
        combo().setAttribute('disabled', '');
      });
      expect(document.activeElement).toBe(document.body);
      // AWAY move during the disabled window: pointerdown outside
      // the picker cancels the pending settle reclaim.
      await act(async () => { fireEvent.pointerDown(away); });
      await act(async () => { rerender(<GpuPicker value="auto" onChange={onChange} disabled={false} />); });
      await act(async () => {});
      expect(document.activeElement).toBe(document.body); // NOT reclaimed
      expect(document.activeElement).not.toBe(combo());
      // Control twin: a fresh disabled cycle WITHOUT an away move
      // reclaims the trigger on re-enable (record was consumed).
      await act(async () => { combo().focus(); });
      expect(document.activeElement).toBe(combo());
      await act(async () => { rerender(<GpuPicker value="auto" onChange={onChange} disabled />); });
      await act(async () => {
        combo().removeAttribute('disabled');
        combo().blur();
        combo().setAttribute('disabled', '');
      });
      expect(document.activeElement).toBe(document.body);
      await act(async () => { rerender(<GpuPicker value="auto" onChange={onChange} disabled={false} />); });
      await waitFor(() => expect(document.activeElement).toBe(combo()));
    } finally {
      away.remove();
      document.body.removeAttribute('tabindex');
    }
  });

  it('round-48 #96: Dropdown TAB leg — Tab closes the menu WITHOUT choosing or preventing default, and clears the type-ahead search (closed-menu Tab likewise inert)', async () => {
    const onChange = vi.fn();
    const options: Array<readonly [string, string]> = [
      ['alpine', 'Alpine'], ['apple', 'Apple'], ['beta', 'Beta'],
    ];
    render(<Dropdown label="Test" value="beta" options={options} onChange={onChange} />);
    const combo = screen.getByRole('combobox', { name: 'Test' }) as HTMLButtonElement;
    combo.focus();
    // Closed-menu Tab: not claimed, nothing chooses, stays closed.
    expect(fireEvent.keyDown(combo, { key: 'Tab' })).toBe(true);
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(onChange).not.toHaveBeenCalled();
    // Open via type-ahead ('a' → Alpine highlighted, menu open).
    await act(async () => { fireEvent.keyDown(combo, { key: 'a' }); });
    expect(screen.getByRole('listbox', { name: 'Test' })).toBeTruthy();
    expect(screen.getAllByRole('option').findIndex((o) => o.className.includes('is-highlighted'))).toBe(0);
    // Tab: closes WITHOUT choosing the highlighted Alpine and
    // WITHOUT preventing default (focus must continue tabbing on).
    expect(fireEvent.keyDown(combo, { key: 'Tab' })).toBe(true);
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(combo.getAttribute('aria-expanded')).toBe('false');
    expect(onChange).not.toHaveBeenCalled();
    expect(combo.textContent).toContain('Beta'); // value unchanged
    expect(document.activeElement).toBe(combo); // handler does not move focus itself
    // Type-ahead search was CLEARED by the Tab: an immediate 'p'
    // (well within 650ms of the 'a') starts FRESH — no option starts
    // with 'p', so the menu stays closed. A retained 'a' would
    // accumulate to 'ap' and open on Apple.
    await act(async () => { fireEvent.keyDown(combo, { key: 'p' }); });
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(onChange).not.toHaveBeenCalled();
  });

  it('round-49 #96: NON-STRING value legs — 42/null/true/object/undefined saved values never throw (loading or landed), land on auto (recommended GPU), never pose as a "(not found)" option, and picking a GPU still emits its adapter key', async () => {
    for (const badValue of [42, null, true, { gpu: 'x' }, undefined] as const) {
      invokeMock.mockResolvedValue(twoGpus);
      const onChange = vi.fn();
      const view = render(<GpuPicker value={badValue as never} onChange={onChange} />);
      const combo = screen.getByRole('combobox', { name: 'Graphics card' });
      // Lands on auto => the RECOMMENDED adapter (NVIDIA in this fixture).
      await waitFor(() => expect(combo.textContent, String(badValue)).toContain('NVIDIA GeForce RTX 4080 (dedicated, recommended)'));
      expect(combo.textContent, String(badValue)).not.toContain('(not found)');
      expect(combo.textContent, String(badValue)).not.toContain('(loading');
      // Picking AMD still emits its adapter key from the auto landing.
      await act(async () => { fireEvent.click(combo); });
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'AMD Radeon(TM) Graphics (integrated)' })); });
      expect(onChange, String(badValue)).toHaveBeenCalledWith('adapter:AMD Radeon(TM) Graphics');
      view.unmount();
    }
  });

  it('round-49 #96: options EMPTY list — an empty adapter list offers only Automatic (no in-use line, no one-GPU subtitle), and a later non-empty reload for the same value replaces the options', async () => {
    vi.useFakeTimers();
    try {
      let list: unknown = [];
      invokeMock.mockImplementation(async () => list);
      const view = render(<GpuPicker value="auto" onChange={vi.fn()} />);
      await act(async () => {});
      const combo = screen.getByRole('combobox', { name: 'Graphics card' });
      expect(combo.textContent).toContain('Automatic (recommended)');
      expect(screen.queryByRole('status')).toBeNull(); // no in-use adapter in an empty list
      expect(document.body.textContent).not.toContain('This computer has one GPU.');
      await act(async () => { fireEvent.click(combo); });
      expect(screen.getAllByRole('option').map((o) => o.textContent)).toEqual(['Automatic (recommended)']);
      await act(async () => { fireEvent.keyDown(combo, { key: 'Escape' }); });
      // The empty list keeps retrying (bounded backoff): when a GPU
      // finally enumerates, the options gain it without a remount.
      list = twoGpus;
      await vi.advanceTimersByTimeAsync(600); // first retry (500ms backoff)
      await act(async () => {});
      await vi.waitFor(() => expect(combo.textContent).toContain('NVIDIA GeForce RTX 4080 (dedicated, recommended)'));
      view.unmount();
    } finally {
      vi.useRealTimers();
    }
  });

  it('round-49 #96: options SHRINK-to-empty on the same-value reload — a landed 2-GPU list whose 2500ms reload returns [] RETAINS the landed options while retrying (never blanks to auto-only); a VALUE change to an empty list shrinks to auto + the loading placeholder', async () => {
    vi.useFakeTimers();
    try {
      let calls = 0;
      invokeMock.mockImplementation(async () => {
        calls += 1;
        return calls === 1 ? twoGpus : [];
      });
      const view = render(<GpuPicker value="auto" onChange={vi.fn()} />);
      await act(async () => {});
      const combo = screen.getByRole('combobox', { name: 'Graphics card' });
      await vi.waitFor(() => expect(combo.textContent).toContain('NVIDIA GeForce RTX 4080 (dedicated, recommended)'));
      // The 2500ms post-change reload now returns [] (enumeration
      // hiccup): the landed list is RETAINED (options stay both GPUs),
      // only the retry chain continues in the background.
      await vi.advanceTimersByTimeAsync(2500);
      await act(async () => {});
      expect(calls).toBeGreaterThanOrEqual(2);
      expect(combo.textContent).toContain('NVIDIA GeForce RTX 4080 (dedicated, recommended)');
      await act(async () => { fireEvent.click(combo); });
      expect(screen.getAllByRole('option').map((o) => o.textContent)).toEqual([
        'AMD Radeon(TM) Graphics (integrated)',
        'NVIDIA GeForce RTX 4080 (dedicated, recommended)',
      ]);
      await act(async () => { fireEvent.keyDown(combo, { key: 'Escape' }); });
      view.unmount();
    } finally {
      vi.useRealTimers();
    }
    // Value-change shrink: rerendering with a saved adapter value
    // restarts the load from the loading placeholder, so an empty
    // list there shows auto + "(loading…)" only (the previous value's
    // GPUs are gone) — never the stale two-GPU options.
    invokeMock.mockResolvedValue(twoGpus);
    const view = render(<GpuPicker value="auto" onChange={vi.fn()} />);
    const combo = screen.getByRole('combobox', { name: 'Graphics card' });
    await waitFor(() => expect(combo.textContent).toContain('NVIDIA GeForce RTX 4080 (dedicated, recommended)'));
    invokeMock.mockResolvedValue([]);
    view.rerender(<GpuPicker value="adapter:AMD Radeon(TM) Graphics" onChange={vi.fn()} />);
    await act(async () => {});
    expect(combo.textContent).toContain('AMD Radeon(TM) Graphics (loading…)');
    expect(combo.textContent).not.toContain('NVIDIA');
    await act(async () => { fireEvent.click(combo); });
    expect(screen.getAllByRole('option').map((o) => o.textContent)).toEqual([
      'Automatic (recommended)',
      'AMD Radeon(TM) Graphics (loading…)',
    ]);
    view.unmount();
  });

  it('round-50 #96: multi-GPU subtitle — with TWO usable GPUs the subtitle is exactly the recommended line with NO one-GPU sentence; the single-GPU control carries it', async () => {
    invokeMock.mockResolvedValue(twoGpus);
    const multi = await act(async () => render(<GpuPicker value="auto" onChange={vi.fn()} />));
    const multiSubtitle = screen.getByText('The recommended GPU drives your displays.');
    expect(multiSubtitle.textContent).toBe('The recommended GPU drives your displays.');
    expect(screen.queryByText(/This computer has one GPU/)).toBeNull();
    multi.unmount();
    invokeMock.mockResolvedValue([twoGpus[0]]);
    const single = await act(async () => render(<GpuPicker value="auto" onChange={vi.fn()} />));
    expect(screen.getByText(/This computer has one GPU\./)).toBeTruthy();
    single.unmount();
  });

  it('round-53 #96: value-change RESET during BACKOFF — a pending retry timer from the OLD value never fires a load after the value changes, and the new value starts from (loading…), not the old value\'s (couldn\'t load list) branding', async () => {
    vi.useFakeTimers();
    try {
      const gpuCalls = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters').length;
      let releaseNewLoad!: (list: unknown) => void;
      const newLoadGate = new Promise<unknown>((resolve) => { releaseNewLoad = resolve; });
      invokeMock
        .mockRejectedValueOnce(new Error('enumeration down53'))
        .mockImplementationOnce(() => newLoadGate)
        .mockResolvedValue(twoGpus);
      const onChange = vi.fn();
      const { rerender } = render(<GpuPicker value="adapter:Old Gone GPU" onChange={onChange} />);
      await act(async () => {});
      await act(async () => {});
      const combo = screen.getByRole('combobox', { name: 'Graphics card' });
      expect(combo.textContent).toContain("Old Gone GPU (couldn't load list)");
      expect(gpuCalls()).toBe(1); // retry scheduled at +500ms for the OLD value
      // Value changes BEFORE the retry fires: branding resets to loading
      // (the new value's load is gated, so the placeholder is observable).
      await act(async () => { rerender(<GpuPicker value="adapter:New Gone GPU" onChange={onChange} />); });
      expect(combo.textContent).toContain('New Gone GPU (loading…)');
      expect(combo.textContent).not.toContain("couldn't load list");
      await act(async () => { releaseNewLoad(twoGpus); });
      await act(async () => {});
      // The new value's own load landed (missing name judged against it).
      expect(combo.textContent).toContain('New Gone GPU (not found)');
      expect(gpuCalls()).toBe(2);
      // Past the OLD value's retry due time: its timer was cleared by the
      // effect cleanup — no extra load may fire for the superseded value.
      await act(async () => { await vi.advanceTimersByTimeAsync(600); });
      await act(async () => {});
      expect(gpuCalls()).toBe(2);
      // The NEW value's own 2500ms post-change reload still fires on time.
      await act(async () => { await vi.advanceTimersByTimeAsync(1900); });
      await act(async () => {});
      expect(gpuCalls()).toBe(3);
      expect(combo.textContent).toContain('New Gone GPU (not found)');
    } finally {
      vi.useRealTimers();
    }
  });

  it('round-53 #96: value-change RESET while a load is IN FLIGHT — the stale load settling after the change (success AND failure twins) never publishes over the new value\'s list/branding', async () => {
    // Success twin: stale success with a different list.
    {
      vi.useFakeTimers();
      try {
        const freshList = [{ name: 'Fresh53 GPU', kind: 'dedicated', inUse: true, recommended: true }];
        const staleList = [{ name: 'Stale53 GPU', kind: 'integrated', inUse: true, recommended: true }];
        let releaseStale!: (list: unknown) => void;
        const staleGate = new Promise<unknown>((resolve) => { releaseStale = resolve; });
        invokeMock.mockImplementationOnce(() => staleGate).mockResolvedValue(freshList);
        const onChange = vi.fn();
        const view = render(<GpuPicker value="adapter:Old53 GPU" onChange={onChange} />);
        await act(async () => {});
        const combo = screen.getByRole('combobox', { name: 'Graphics card' });
        expect(combo.textContent).toContain('Old53 GPU (loading…)');
        // Value changes while the first load is still gated: the new
        // value's load lands first and publishes.
        await act(async () => { view.rerender(<GpuPicker value="adapter:Fresh53 GPU" onChange={onChange} />); });
        await act(async () => {});
        await act(async () => {});
        expect(combo.textContent).toContain('Fresh53 GPU (dedicated)');
        expect(screen.getByRole('status').textContent).toBe('In use: Fresh53 GPU');
        // The stale load now settles with a DIFFERENT list: the value-change
        // cleanup bumped its token, so it must never publish.
        await act(async () => { releaseStale(staleList); });
        await act(async () => {});
        expect(combo.textContent).toContain('Fresh53 GPU (dedicated)');
        expect(combo.textContent).not.toContain('Stale53 GPU');
        expect(screen.getByRole('status').textContent).toBe('In use: Fresh53 GPU');
      } finally {
        vi.useRealTimers();
        cleanup();
        invokeMock.mockReset();
      }
    }
    // Failure twin: stale rejection after the change brands nothing.
    {
      vi.useFakeTimers();
      try {
        const freshList = [{ name: 'Fresh53 GPU', kind: 'dedicated', inUse: true, recommended: true }];
        let rejectStale!: (err: Error) => void;
        const staleGate = new Promise<unknown>((_resolve, reject) => { rejectStale = reject; });
        invokeMock.mockImplementationOnce(() => staleGate).mockResolvedValue(freshList);
        const onChange = vi.fn();
        const view = render(<GpuPicker value="adapter:Old53 GPU" onChange={onChange} />);
        await act(async () => {});
        const combo = screen.getByRole('combobox', { name: 'Graphics card' });
        await act(async () => { view.rerender(<GpuPicker value="adapter:Fresh53 GPU" onChange={onChange} />); });
        await act(async () => {});
        await act(async () => {});
        expect(combo.textContent).toContain('Fresh53 GPU (dedicated)');
        await act(async () => { rejectStale(new Error('stale enumeration down53')); });
        await act(async () => {});
        expect(combo.textContent).toContain('Fresh53 GPU (dedicated)');
        expect(combo.textContent).not.toContain("couldn't load list");
        expect(combo.textContent).not.toContain('(loading…)');
      } finally {
        vi.useRealTimers();
      }
    }
  });

  it('round-56 #96: SYNC-THROW invoke leg — a synchronously throwing gpu_list_adapters invoke (bridge down before any promise exists) brands (couldn\'t load list) exactly like a rejection, then the backoff retry lands the list', async () => {
    vi.useFakeTimers();
    try {
      invokeMock.mockImplementationOnce(() => { throw new Error('sync enumeration boom56'); }).mockResolvedValue(twoGpus);
      await act(async () => { render(<GpuPicker value="adapter:Old GPU" onChange={vi.fn()} />); });
      await act(async () => {});
      const combo = screen.getByRole('combobox', { name: 'Graphics card' });
      expect(combo.textContent).toContain("Old GPU (couldn't load list)");
      expect(combo.textContent).not.toContain('(not found)');
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(1);
      await act(async () => { await vi.advanceTimersByTimeAsync(499); });
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(1);
      await act(async () => { await vi.advanceTimersByTimeAsync(1); });
      await act(async () => {});
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'gpu_list_adapters')).toHaveLength(2);
      expect(combo.textContent).toContain('Old GPU (not found)');
      expect(combo.textContent).not.toContain("couldn't load list");
    } finally {
      vi.useRealTimers();
    }
  });
});
