// @vitest-environment jsdom
// tests/round13.test.tsx — modal focus/Escape layering, settings rollback, cancel result.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render } from '@testing-library/react';
import React, { useRef } from 'react';

const invokeMock = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
  convertFileSrc: (p: string) => p,
}));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => vi.fn()), emit: vi.fn(async () => undefined) }));

import { useModalFocus } from '../src/lib/useModalFocus';
import { FeedbackHost } from '../src/components/Feedback';
import { confirmAction, useFeedback } from '../src/store/feedback';
import { useAppStore } from '../src/store/useAppStore';

// Round-38 slice94 #5: capture the pristine store states at load so
// beforeEach can restore them wholesale — a test's seeded settings
// (e.g. the rollback leg's {fpsCap:30}) or a queued confirm must not
// leak into the next test.
const initialAppState = useAppStore.getState();

beforeEach(() => {
  invokeMock.mockReset();
  useAppStore.setState(initialAppState, true);
  useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
});
afterEach(() => cleanup());

const Dialog: React.FC<{ onClose: () => void; busy?: boolean; active?: boolean }> = ({ onClose, busy, active = true }) => {
  const ref = useRef<HTMLDivElement>(null);
  useModalFocus(active, ref, onClose);
  return (
    <div ref={ref} role="dialog">
      <button disabled={busy}>first</button>
      <button>middle</button>
      <button disabled={busy}>last</button>
    </div>
  );
};

describe('useModalFocus', () => {
  it('skips disabled buttons when wrapping Tab', () => {
    const { getByText } = render(<Dialog onClose={() => {}} busy />);
    const middle = getByText('middle');
    expect(document.activeElement).toBe(middle);
    // With only one enabled control, wrapping is a no-op for focus, so pin the
    // handler itself: it must claim (preventDefault) both Tab directions.
    // fireEvent returns false from dispatchEvent when the default was prevented.
    expect(fireEvent.keyDown(document, { key: 'Tab' })).toBe(false);
    expect(document.activeElement).toBe(middle);
    expect(fireEvent.keyDown(document, { key: 'Tab', shiftKey: true })).toBe(false);
    expect(document.activeElement).toBe(middle);
    // Focus dropped to <body>: Tab pulls it back to the only enabled control,
    // skipping the disabled first/last buttons (focus would stay on <body> if
    // the handler were gone). Round-33: the pull-in CLAIMs the key
    // (preventDefault → fireEvent false) in both directions — a
    // pull-in that forgot preventDefault would leak the Tab to the
    // browser's own order after yanking focus.
    (document.activeElement as HTMLElement).blur();
    expect(fireEvent.keyDown(document, { key: 'Tab' })).toBe(false);
    expect(document.activeElement).toBe(middle);
    // Round-37 #16 — REVERSE pull-in: Shift+Tab dropped to <body> with the
    // first AND last controls disabled must claim the key and land on the
    // only enabled control (middle), skipping the disabled LAST button a
    // direction-aware reverse pull-in would otherwise target. A
    // direction-blind or disabled-blind reverse pull-in lands on <body>
    // (disabled last.focus() no-ops) or leaks the Tab.
    (document.activeElement as HTMLElement).blur();
    expect(document.activeElement).toBe(document.body);
    expect(fireEvent.keyDown(document, { key: 'Tab', shiftKey: true })).toBe(false);
    expect(document.activeElement).toBe(middle);
  });

  it('pulls focus back in when it was dropped to the body (Tab → first, Shift+Tab → last: direction-aware)', () => {
    const { getByText } = render(<Dialog onClose={() => {}} />);
    (document.activeElement as HTMLElement).blur();
    // Round-33: the pull-in claims the Tab in EACH direction
    // (preventDefault → fireEvent returns false).
    expect(fireEvent.keyDown(document, { key: 'Tab' })).toBe(false);
    expect(document.activeElement).toBe(getByText('first'));
    // DIRECTION pin: Shift+Tab dropped to <body> pulls back to the LAST
    // tabbable control, not the first — a direction-blind pull-in (always
    // items[0]) would land on 'first' here. Focus would stay on <body>
    // if the handler were gone at all.
    (document.activeElement as HTMLElement).blur();
    expect(fireEvent.keyDown(document, { key: 'Tab', shiftKey: true })).toBe(false);
    expect(document.activeElement).toBe(getByText('last'));
  });

  it('round-38 slice94 #2: modifier+Tab (ctrl/meta/alt) is NOT trapped — never prevented, focus unchanged at both edges and from <body>', () => {
    const { getByText } = render(<Dialog onClose={() => {}} />);
    const first = getByText('first');
    const last = getByText('last');
    const modifiers: Array<Record<string, boolean>> = [
      { ctrlKey: true },
      { metaKey: true },
      { altKey: true },
      { ctrlKey: true, shiftKey: true },
      { metaKey: true, shiftKey: true },
      { altKey: true, shiftKey: true },
    ];
    // FORWARD edge (plain Tab from last wraps + claims — pinned in the
    // #16 leg above): every modifier+Tab must pass through UNCLAIMED
    // (fireEvent true = default not prevented) with focus unmoved —
    // Ctrl/Cmd+Tab browser tab-switching and Alt+Tab app-switching must
    // never be swallowed by the trap.
    (last as HTMLElement).focus();
    expect(document.activeElement).toBe(last);
    for (const mod of modifiers) {
      expect(fireEvent.keyDown(document, { key: 'Tab', ...mod })).toBe(true);
      expect(document.activeElement).toBe(last);
    }
    // REVERSE edge (plain Shift+Tab from first wraps): modifier variants
    // likewise pass through untouched.
    (first as HTMLElement).focus();
    expect(document.activeElement).toBe(first);
    for (const mod of modifiers) {
      expect(fireEvent.keyDown(document, { key: 'Tab', shiftKey: true, ...mod })).toBe(true);
      expect(document.activeElement).toBe(first);
    }
    // From <body> (plain Tab/Shift+Tab pull focus IN and claim): a
    // modifier+Tab must not be claimed or pull focus in either.
    (document.activeElement as HTMLElement).blur();
    expect(document.activeElement).toBe(document.body);
    for (const mod of modifiers) {
      expect(fireEvent.keyDown(document, { key: 'Tab', ...mod })).toBe(true);
      expect(document.activeElement).toBe(document.body);
    }
  });

  it('round-54 #94: popover TAB-CYCLING (all enabled) — Tab from the LAST wraps to the first (claimed), Shift+Tab from the FIRST wraps to the last (claimed), and a mid-list Tab is left UNCLAIMED for the browser order; the full cycle repeats identically', () => {
    const { getByText } = render(<Dialog onClose={() => {}} />);
    const first = getByText('first') as HTMLElement;
    const middle = getByText('middle') as HTMLElement;
    const last = getByText('last') as HTMLElement;
    // Forward edge: last + Tab wraps to first and claims the key.
    last.focus();
    expect(document.activeElement).toBe(last);
    expect(fireEvent.keyDown(document, { key: 'Tab' })).toBe(false);
    expect(document.activeElement).toBe(first);
    // Reverse edge: first + Shift+Tab wraps to last and claims the key.
    expect(fireEvent.keyDown(document, { key: 'Tab', shiftKey: true })).toBe(false);
    expect(document.activeElement).toBe(last);
    // Mid-list: neither direction is claimed (browser order proceeds).
    middle.focus();
    expect(fireEvent.keyDown(document, { key: 'Tab' })).toBe(true);
    expect(document.activeElement).toBe(middle); // handler did not move/claim
    expect(fireEvent.keyDown(document, { key: 'Tab', shiftKey: true })).toBe(true);
    expect(document.activeElement).toBe(middle);
    // First + Tab (forward, non-edge) and last + Shift+Tab (reverse,
    // non-edge) are likewise unclaimed.
    first.focus();
    expect(fireEvent.keyDown(document, { key: 'Tab' })).toBe(true);
    expect(document.activeElement).toBe(first);
    last.focus();
    expect(fireEvent.keyDown(document, { key: 'Tab', shiftKey: true })).toBe(true);
    expect(document.activeElement).toBe(last);
    // The cycle is repeatable: edges wrap again after a full pass.
    expect(fireEvent.keyDown(document, { key: 'Tab' })).toBe(false);
    expect(document.activeElement).toBe(first);
  });

  it('one Escape closes only the confirm dialog opened over a modal', async () => {
    const onClose = vi.fn();
    const view = render(<><Dialog onClose={onClose} /><FeedbackHost /></>);
    let answer: Promise<boolean> | undefined;
    act(() => { answer = confirmAction('Sure?', 'Yes'); });
    // Round-37 #17 precondition: the confirm itself holds focus (on its
    // Cancel button — the safe default) BEFORE Escape. Without this pin
    // the Escape leg below could pass while focus actually sat in the
    // modal underneath (the modal's own Escape handler would then be the
    // thing closing the confirm layer, not the confirm's).
    expect(document.activeElement).toBe(view.getByRole('button', { name: 'Cancel' }));
    fireEvent.keyDown(document, { key: 'Escape' });
    await expect(answer).resolves.toBe(false);
    expect(onClose).not.toHaveBeenCalled();
    // Closing the confirm restores focus into the modal underneath (to the
    // button focused when the confirm opened), not to <body>.
    expect(document.activeElement).toBe(view.getByText('first'));
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('round-43 #94: held-Escape auto-repeat — repeats never cascade: single dialog ignores repeat entirely; stacked confirm+modal: repeat after the first press cannot close the layer underneath', async () => {
    // Single dialog: a repeat-only Escape must not close at all
    // (and is swallowed — fireEvent false = default prevented).
    const onClose = vi.fn();
    const view = render(<Dialog onClose={onClose} />);
    expect(fireEvent.keyDown(document, { key: 'Escape', repeat: true })).toBe(false);
    expect(onClose).not.toHaveBeenCalled();
    expect(fireEvent.keyDown(document, { key: 'Escape', repeat: true })).toBe(false);
    expect(onClose).not.toHaveBeenCalled();
    // A fresh (non-repeat) press closes exactly once.
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(onClose).toHaveBeenCalledTimes(1);
    view.unmount();

    // Stacked: confirm over a modal. The first press closes ONLY the
    // confirm; held repeats of that same press reaching the now-top
    // modal must be swallowed, not close it. A later fresh press does.
    const onClose2 = vi.fn();
    const view2 = render(<><Dialog onClose={onClose2} /><FeedbackHost /></>);
    let answer: Promise<boolean> | undefined;
    act(() => { answer = confirmAction('Sure?', 'Yes'); });
    fireEvent.keyDown(document, { key: 'Escape' });
    await expect(answer).resolves.toBe(false);
    expect(onClose2).not.toHaveBeenCalled();
    // Held repeats of the SAME press (now arriving at the underlying
    // modal, which is top again): swallowed, modal survives.
    expect(fireEvent.keyDown(document, { key: 'Escape', repeat: true })).toBe(false);
    expect(onClose2).not.toHaveBeenCalled();
    expect(fireEvent.keyDown(document, { key: 'Escape', repeat: true })).toBe(false);
    expect(onClose2).not.toHaveBeenCalled();
    // Fresh press: closes the modal exactly once.
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(onClose2).toHaveBeenCalledTimes(1);
    view2.unmount();
  });

  it('round-45 #94: IME composition Escape shield — isComposing and keyCode-229 Escapes neither close the dialog nor preventDefault (composition cancel preserved); the next plain Escape closes', () => {
    const onClose = vi.fn();
    render(<Dialog onClose={onClose} />);
    // isComposing Escape: shielded. Not closed, and NOT prevented —
    // fireEvent returns false only when defaultPrevented, so `true`
    // pins that the browser's composition-cancel default survives.
    expect(fireEvent.keyDown(document, { key: 'Escape', isComposing: true })).toBe(true);
    expect(onClose).not.toHaveBeenCalled();
    // keyCode-229 Escape (engines that don't set isComposing): same shield.
    expect(fireEvent.keyDown(document, { key: 'Escape', keyCode: 229 })).toBe(true);
    expect(onClose).not.toHaveBeenCalled();
    // Composition over: the plain Escape closes exactly once (and is
    // claimed: preventDefault -> fireEvent false).
    expect(fireEvent.keyDown(document, { key: 'Escape' })).toBe(false);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('restores focus to the opener when the modal deactivates', () => {
    const opener = document.createElement('button');
    opener.textContent = 'opener';
    document.body.appendChild(opener);
    opener.focus();
    try {
      const onClose = vi.fn();
      const { rerender, getByText } = render(<Dialog onClose={onClose} />);
      expect(document.activeElement).toBe(getByText('first'));
      rerender(<Dialog onClose={onClose} active={false} />);
      expect(document.activeElement).toBe(opener);
    } finally {
      opener.remove();
    }
  });

  it('restores focus to the opener on unmount', () => {
    const opener = document.createElement('button');
    opener.textContent = 'opener';
    document.body.appendChild(opener);
    opener.focus();
    try {
      const { unmount, getByText } = render(<Dialog onClose={() => {}} />);
      expect(document.activeElement).toBe(getByText('first'));
      unmount();
      expect(document.activeElement).toBe(opener);
    } finally {
      opener.remove();
    }
  });
});

describe('store', () => {
  it('rolls the optimistic setting back when the write and the re-read both fail', async () => {
    useAppStore.setState({ settings: { fpsCap: 30 } as never });
    // Round-37 #18: gate the UPDATE so the optimistic publish is observable
    // mid-flight (before any backend settle), and pin the exact invoke
    // sequence — update first (with the patch), then ONE rollback re-read.
    let rejectUpdate!: (err: Error) => void;
    const updateGate = new Promise<unknown>((_resolve, reject) => { rejectUpdate = reject; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') return updateGate;
      if (cmd === 'settings_get') throw new Error('down');
      return null;
    });
    const write = useAppStore.getState().updateSettings({ fpsCap: 99 } as never);
    const writeAssert = expect(write).rejects.toThrow('down');
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'settings_update')).toBe(true));
    // Optimistic publish: the new value is visible BEFORE the backend
    // settles (only the update invoke has fired — no verify read yet)…
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 99 });
    expect(invokeMock.mock.calls).toEqual([
      ['settings_update', { settings: { fpsCap: 99 } }],
    ]);
    // …the write + re-read both fail → rollback to the pre-write value.
    rejectUpdate(new Error('down'));
    await writeAssert;
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 30 });
    expect(invokeMock.mock.calls).toEqual([
      ['settings_update', { settings: { fpsCap: 99 } }],
      ['settings_get', undefined],
    ]);
  });

  it('round-39 #21: rollback publishes CONFIRMED (not the pending predecessor optimistic) and throws the ORIGINAL update error (not the re-read error) — distinct errors, predecessor still pending', async () => {
    useAppStore.setState({ settings: { fpsCap: 30 } as never });
    // Write1 (fpsCap 99) starts and its update invoke is HELD: its
    // optimistic 99 is showing but NEVER confirmed.
    let rejectFirstUpdate!: (err: Error) => void;
    const firstUpdateGate = new Promise<unknown>((_resolve, reject) => { rejectFirstUpdate = reject; });
    let updates = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') {
        updates += 1;
        if (updates === 1) return firstUpdateGate;
        throw new Error('write2 update refused DISTINCT');
      }
      if (cmd === 'settings_get') throw new Error('write2 re-read down DISTINCT');
      return null;
    });
    const first = useAppStore.getState().updateSettings({ fpsCap: 99 } as never);
    const firstAssert = expect(first).rejects.toThrow('write1 update refused DISTINCT');
    await vi.waitFor(() => expect(updates).toBe(1));
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 99 }); // write1 optimistic, unconfirmed
    // Write2 starts behind write1: its `before` snapshot is write1's
    // optimistic 99, but the CONFIRMED base (seeded at write1's start,
    // inFlight was 0 then) is still 30 — write2 must NOT reseed it.
    const second = useAppStore.getState().updateSettings({ fpsCap: 55 } as never);
    const secondAssert = expect(second).rejects.toThrow('write2 update refused DISTINCT');
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 55 }); // write2 optimistic
    // Write1's update now refuses: superseded + never landed → it
    // rejects with its ORIGINAL error, issues NO re-read, and publishes
    // nothing over write2's optimistic value.
    rejectFirstUpdate(new Error('write1 update refused DISTINCT'));
    await firstAssert;
    // (No intermediate settings pin here: unblocking write1 also
    // unblocks write2's chained update, which settles on microtasks
    // before this continuation runs — the final pins below cover the
    // rollback value.)
    // Write2's chained update refuses too; its rollback re-read fails
    // with a DISTINCT error. Two pins the same-message leg above cannot
    // make: (a) the thrown error is write2's ORIGINAL update error, not
    // the re-read's; (b) the published rollback is the CONFIRMED base
    // (30) — not write2's `before` (write1's still-unconfirmed
    // optimistic 99) and not its own optimistic 55.
    await secondAssert;
    await expect(second).rejects.not.toThrow('re-read down DISTINCT');
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 30 });
    expect(invokeMock.mock.calls).toEqual([
      ['settings_update', { settings: { fpsCap: 99 } }],
      ['settings_update', { settings: { fpsCap: 55 } }],
      ['settings_get', undefined],
    ]);
  });

  it('round-46 #94: rollback re-read DIFFERENT value — update rejected, re-read holds a third value: publishes the RE-READ value and throws the ORIGINAL update error; the re-read becomes the confirmed rollback target', async () => {
    useAppStore.setState({ settings: { fpsCap: 30 } as never });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') throw new Error('update refused46');
      if (cmd === 'settings_get') return { fpsCap: 77, transitionType: 'crossfade' };
      return null;
    });
    const write = useAppStore.getState().updateSettings({ fpsCap: 99 } as never);
    await expect(write).rejects.toThrow('update refused46');
    // Neither the pre-write confirmed (30) nor the optimistic (99): the
    // rollback publishes the backend re-read value verbatim, and the
    // thrown error is the ORIGINAL update error (a landed-write
    // resolve here would be wrong — this update never landed).
    expect(useAppStore.getState().settings).toEqual({ fpsCap: 77, transitionType: 'crossfade' });
    expect(invokeMock.mock.calls).toEqual([
      ['settings_update', { settings: { fpsCap: 99 } }],
      ['settings_get', undefined],
    ]);
    // The re-read was NOTED confirmed: a follow-up write whose update AND
    // re-read both fail now rolls back to 77 (not 30, not 99).
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') throw new Error('followup refused46');
      if (cmd === 'settings_get') throw new Error('followup re-read down46');
      return null;
    });
    await expect(useAppStore.getState().updateSettings({ fpsCap: 55 } as never)).rejects.toThrow('followup refused46');
    expect(useAppStore.getState().settings).toEqual({ fpsCap: 77, transitionType: 'crossfade' });
  });

  it('round-46 #94: rollback re-read INTENDED value — update landed, first verify read fails, rollback re-read shows the intended value: write RESOLVES and publishes it', async () => {
    useAppStore.setState({ settings: { fpsCap: 30 } as never });
    let gets = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') return null;
      if (cmd === 'settings_get') {
        gets += 1;
        if (gets === 1) throw new Error('verify read down46');
        // fpsCap 60: 99 would canonicalize to 60 in the intended-check
        // (fpsCap admits only display_native/30/60/120), so 60 is the
        // value a landed patch of 60 re-reads as.
        return { fpsCap: 60 };
      }
      return null;
    });
    // The rollback re-read proves the land: no throw, intended value published.
    await expect(useAppStore.getState().updateSettings({ fpsCap: 60 } as never)).resolves.toBeUndefined();
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60 });
    expect(invokeMock.mock.calls).toEqual([
      ['settings_update', { settings: { fpsCap: 60 } }],
      ['settings_get', undefined],
      ['settings_get', undefined],
    ]);
  });

  it('round-46 #94: rollback re-read DIFFERENT value on a LANDED write — update landed, verify fails, re-read holds another value: publishes the re-read and throws the VERIFY error', async () => {
    useAppStore.setState({ settings: { fpsCap: 30 } as never });
    let gets = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') return null;
      if (cmd === 'settings_get') {
        gets += 1;
        if (gets === 1) throw new Error('verify read down46-C');
        return { fpsCap: 66 };
      }
      return null;
    });
    // Landed but re-read ≠ intended (and no superseding write/landing):
    // NOT the resolve path — the re-read value still publishes (it is
    // the backend truth), and the FIRST verify error propagates.
    await expect(useAppStore.getState().updateSettings({ fpsCap: 99 } as never)).rejects.toThrow('verify read down46-C');
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 66 });
    expect(invokeMock.mock.calls).toEqual([
      ['settings_update', { settings: { fpsCap: 99 } }],
      ['settings_get', undefined],
      ['settings_get', undefined],
    ]);
  });

  it('round-47 #94: rollback re-read RESOLVED-MALFORMED (null/array/string) on a REJECTED update — synthesis publishes the confirmed base and throws the ORIGINAL update error (never the malformed-value error)', async () => {
    for (const garbage of [null, ['not', 'settings'], 'not-settings-47'] as const) {
      invokeMock.mockReset();
      useAppStore.setState({ settings: { fpsCap: 30 } as never });
      let gets = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') throw new Error('update refused47');
        if (cmd === 'settings_get') {
          gets += 1;
          return garbage;
        }
        return null;
      });
      // The malformed re-read is a read FAILURE (inner catch): the
      // rollback publishes the last confirmed settings ({fpsCap:30},
      // synthesized/confirmed base — NOT the garbage, NOT optimistic 99)
      // and the ORIGINAL update error propagates.
      await expect(useAppStore.getState().updateSettings({ fpsCap: 99 } as never)).rejects.toThrow('update refused47');
      expect(useAppStore.getState().settings).toEqual({ fpsCap: 30 });
      expect(gets).toBe(1); // exactly one rollback re-read, no retry loop
      expect(invokeMock.mock.calls).toEqual([
        ['settings_update', { settings: { fpsCap: 99 } }],
        ['settings_get', undefined],
      ]);
    }
  });

  it('round-47 #94: rollback re-read RESOLVED-MALFORMED (string) on a LANDED write — synthesis publishes the canonical intended value and RESOLVES (never throws the verify error over landed evidence)', async () => {
    useAppStore.setState({ settings: { fpsCap: 30 } as never });
    let gets = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') return null; // LANDED
      if (cmd === 'settings_get') {
        gets += 1;
        if (gets === 1) throw new Error('verify read down47');
        return 'not-settings-47'; // malformed rollback re-read
      }
      return null;
    });
    // Both verification reads failed (throw, then malformed resolve) on a
    // LANDED write: synthesis notes/publishes the intended canonical
    // value (60) over the confirmed base and the write RESOLVES — the
    // verify error must not surface as a false failure.
    await expect(useAppStore.getState().updateSettings({ fpsCap: 60 } as never)).resolves.toBeUndefined();
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60 });
    expect(gets).toBe(2);
    expect(invokeMock.mock.calls).toEqual([
      ['settings_update', { settings: { fpsCap: 60 } }],
      ['settings_get', undefined],
      ['settings_get', undefined],
    ]);
  });

  it('cancelWorkshopDownload reports whether a download was found', async () => {
    invokeMock.mockResolvedValueOnce(false);
    await expect(useAppStore.getState().cancelWorkshopDownload('2841928371')).resolves.toBe(false);
    invokeMock.mockResolvedValueOnce(true);
    await expect(useAppStore.getState().cancelWorkshopDownload('2841928371')).resolves.toBe(true);
    // Only an explicit false means "not found": a backend that returns
    // nothing (undefined/null) counts as found/cancelled (the !== false rule).
    invokeMock.mockResolvedValueOnce(undefined);
    await expect(useAppStore.getState().cancelWorkshopDownload('2841928371')).resolves.toBe(true);
    invokeMock.mockResolvedValueOnce(null);
    await expect(useAppStore.getState().cancelWorkshopDownload('2841928371')).resolves.toBe(true);
    // Round-32: a REJECTED cancel IPC propagates as a rejection (it must
    // NOT collapse into the found=false return) — the views' .catch legs
    // key their error toast + cancelling-mark clear off this rejection
    // (pinned at the UI level in libraryDownloads/workshopBrowser); the
    // store leg here pins the propagation they rely on. A catch-and-
    // return-false mutant would pass every resolved-value leg above.
    invokeMock.mockRejectedValueOnce(new Error('cancel backend down'));
    await expect(useAppStore.getState().cancelWorkshopDownload('2841928371')).rejects.toThrow('cancel backend down');
    // …and the next call is unaffected (no wedged single-flight): the
    // found=false path still resolves false afterwards.
    invokeMock.mockResolvedValueOnce(false);
    await expect(useAppStore.getState().cancelWorkshopDownload('2841928371')).resolves.toBe(false);
    expect(invokeMock.mock.calls).toEqual([
      ['steam_cancel_download', { urlOrId: '2841928371' }],
      ['steam_cancel_download', { urlOrId: '2841928371' }],
      ['steam_cancel_download', { urlOrId: '2841928371' }],
      ['steam_cancel_download', { urlOrId: '2841928371' }],
      ['steam_cancel_download', { urlOrId: '2841928371' }],
      ['steam_cancel_download', { urlOrId: '2841928371' }],
    ]);
  });
});

describe('round-48 #94 landed-write malformed VERIFY-read legs', () => {
  it('first verify read RESOLVES malformed (landed write): rollback re-read decides — intended value resolves+publishes it, different value publishes it and throws the malformed-verify error, both-malformed synthesizes the intended value and resolves', async () => {
    // Phase A — first read malformed (null), rollback re-read valid
    // INTENDED: the write resolves and publishes the re-read value.
    {
      useAppStore.setState({ settings: { fpsCap: 30 } as never });
      let gets = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null; // LANDED
        if (cmd === 'settings_get') {
          gets += 1;
          return gets === 1 ? null : { fpsCap: 60, transitionType: 'crossfade' };
        }
        return null;
      });
      await expect(useAppStore.getState().updateSettings({ fpsCap: 60 } as never)).resolves.toBeUndefined();
      expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60 });
      expect(invokeMock.mock.calls).toEqual([
        ['settings_update', { settings: { fpsCap: 60 } }],
        ['settings_get', undefined],
        ['settings_get', undefined],
      ]);
    }
    // Phase B — first read malformed (array), rollback re-read valid
    // DIFFERENT value: publishes the re-read (backend truth) and
    // throws the malformed-verify error.
    {
      invokeMock.mockReset();
      useAppStore.setState({ settings: { fpsCap: 30 } as never });
      let gets = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null; // LANDED
        if (cmd === 'settings_get') {
          gets += 1;
          return gets === 1 ? ['not-settings'] : { fpsCap: 77, transitionType: 'crossfade' };
        }
        return null;
      });
      await expect(useAppStore.getState().updateSettings({ fpsCap: 60 } as never))
        .rejects.toThrow('settings_get returned a malformed settings value');
      expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 77 });
      expect(invokeMock.mock.calls).toEqual([
        ['settings_update', { settings: { fpsCap: 60 } }],
        ['settings_get', undefined],
        ['settings_get', undefined],
      ]);
    }
    // Phase C — BOTH reads malformed on a landed write: synthesis
    // publishes the canonical intended value and RESOLVES (the
    // malformed read is a read failure, never a false write failure).
    {
      invokeMock.mockReset();
      useAppStore.setState({ settings: { fpsCap: 30 } as never });
      let gets = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null; // LANDED
        if (cmd === 'settings_get') {
          gets += 1;
          return gets === 1 ? 'not-settings-48' : 42;
        }
        return null;
      });
      await expect(useAppStore.getState().updateSettings({ fpsCap: 60 } as never)).resolves.toBeUndefined();
      expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60 });
      expect(gets).toBe(2);
    }
  });
});

describe('round-49 #94 landed-write rollback legs', () => {
  it('REJECTED update with re-read == INTENDED: still REJECTS with the original update error (stored==intended coincidence proves nothing landed), publishes the re-read value, and notes it confirmed (follow-up failure rolls back to it)', async () => {
    useAppStore.setState({ settings: { fpsCap: 30 } as never });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') throw new Error('update refused49');
      if (cmd === 'settings_get') return { fpsCap: 60, transitionType: 'crossfade' };
      return null;
    });
    // The update never landed (invoke rejected): even though the
    // rollback re-read shows exactly the intended canonical value,
    // the write must REJECT with the original error — resolving here
    // would let a refused same-value save pose as a landed write.
    // The re-read value still publishes (backend truth).
    await expect(useAppStore.getState().updateSettings({ fpsCap: 60 } as never)).rejects.toThrow('update refused49');
    expect(useAppStore.getState().settings).toEqual({ fpsCap: 60, transitionType: 'crossfade' });
    expect(invokeMock.mock.calls).toEqual([
      ['settings_update', { settings: { fpsCap: 60 } }],
      ['settings_get', undefined],
    ]);
    // The re-read was noted confirmed: a follow-up write failing both
    // ways rolls back to 60 (not the pre-write 30).
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') throw new Error('followup refused49');
      if (cmd === 'settings_get') throw new Error('followup re-read down49');
      return null;
    });
    await expect(useAppStore.getState().updateSettings({ fpsCap: 120 } as never)).rejects.toThrow('followup refused49');
    expect(useAppStore.getState().settings).toEqual({ fpsCap: 60, transitionType: 'crossfade' });
  });

  it('SUPERSEDED LANDED write rollback with a NEWER re-read value: the landed write RESOLVES (no false failure), its rollback re-read does NOT publish over the newer write optimistic value, and the newer write then lands clean', async () => {
    useAppStore.setState({ settings: { fpsCap: 30, transitionType: 'crossfade' } as never });
    let rejectVerify1!: (err: Error) => void;
    const verifyGate1 = new Promise<unknown>((_resolve, reject) => { rejectVerify1 = reject; });
    let releaseUpdate2!: () => void;
    const updateGate2 = new Promise<void>((resolve) => { releaseUpdate2 = resolve; });
    let updates = 0;
    let gets = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') {
        updates += 1;
        if (updates === 2) await updateGate2; // write2's invoke held: its verify cannot race write1's rollback
        return null; // both updates LAND
      }
      if (cmd === 'settings_get') {
        gets += 1;
        if (gets === 1) return verifyGate1; // write1 verify read: gated, will reject
        if (gets === 2) return { fpsCap: 120, transitionType: 'crossfade' }; // write1 rollback re-read: NEWER value (write2's fps)
        return { fpsCap: 120, transitionType: 'blur_dissolve' }; // write2 verify read: its intended
      }
      return null;
    });
    const first = useAppStore.getState().updateSettings({ fpsCap: 60 } as never);
    await vi.waitFor(() => expect(gets).toBe(1)); // write1 landed, verify read in flight
    // Write2 starts (supersedes) while write1's verify is gated: its
    // optimistic value shows immediately.
    const second = useAppStore.getState().updateSettings({ fpsCap: 120, transitionType: 'blur_dissolve' } as never);
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 120, transitionType: 'blur_dissolve' });
    // Write1's verify fails; its rollback re-read shows the NEWER value
    // (120/crossfade — write2's fps, not write2's transition). Write1
    // LANDED, so it must RESOLVE (not throw the verify error over a
    // superseded-but-landed write) and must NOT publish the re-read
    // over write2's optimistic transition.
    rejectVerify1(new Error('write1 verify down49'));
    await expect(first).resolves.toBeUndefined();
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 120, transitionType: 'blur_dissolve' });
    // Write2 now lands clean and publishes its verified read.
    releaseUpdate2();
    await expect(second).resolves.toBeUndefined();
    expect(useAppStore.getState().settings).toEqual({ fpsCap: 120, transitionType: 'blur_dissolve' });
    expect(invokeMock.mock.calls).toEqual([
      ['settings_update', { settings: { fpsCap: 60 } }],
      ['settings_get', undefined],
      ['settings_update', { settings: { fpsCap: 120, transitionType: 'blur_dissolve' } }],
      ['settings_get', undefined],
      ['settings_get', undefined],
    ]);
  });
});

describe('round-50 #94 round13 legs', () => {
  it('IME+repeat COMBINED precedence: an Escape that is BOTH composing and auto-repeat takes the IME shield (stopImmediatePropagation only, NO preventDefault — fireEvent true) over the repeat swallow (preventDefault — fireEvent false); neither closes, in single and stacked layers; a plain repeat still preventDefaults', async () => {
    const onClose = vi.fn();
    const view = render(<Dialog onClose={onClose} />);
    // Combined: isComposing + repeat. IME branch must win: not closed,
    // and NOT default-prevented (composition cancel preserved) — the
    // repeat branch alone would have preventDefaulted (false).
    expect(fireEvent.keyDown(document, { key: 'Escape', isComposing: true, repeat: true })).toBe(true);
    expect(onClose).not.toHaveBeenCalled();
    // keyCode-229 + repeat: same IME precedence.
    expect(fireEvent.keyDown(document, { key: 'Escape', keyCode: 229, repeat: true })).toBe(true);
    expect(onClose).not.toHaveBeenCalled();
    // Repeat WITHOUT composition: repeat branch — swallowed WITH
    // preventDefault (false), still not closed.
    expect(fireEvent.keyDown(document, { key: 'Escape', repeat: true })).toBe(false);
    expect(onClose).not.toHaveBeenCalled();
    // Fresh plain press closes once.
    expect(fireEvent.keyDown(document, { key: 'Escape' })).toBe(false);
    expect(onClose).toHaveBeenCalledTimes(1);
    view.unmount();
    // Stacked: IME+repeat over a confirm+modal must close NEITHER layer
    // (the confirm survives the composition escape entirely).
    const onClose2 = vi.fn();
    const view2 = render(<><Dialog onClose={onClose2} /><FeedbackHost /></>);
    let answer: Promise<boolean> | undefined;
    act(() => { answer = confirmAction('Sure50?', 'Yes'); });
    expect(fireEvent.keyDown(document, { key: 'Escape', isComposing: true, repeat: true })).toBe(true);
    expect(onClose2).not.toHaveBeenCalled();
    // The confirm is still answerable (not silently settled false).
    useFeedback.getState().answer(true, useFeedback.getState().confirm!.id);
    await expect(answer).resolves.toBe(true);
    expect(onClose2).not.toHaveBeenCalled();
    // Fresh press now closes the modal.
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(onClose2).toHaveBeenCalledTimes(1);
    view2.unmount();
  });

  it('light snapshotValidMonitors: a throwing policyState (and volume twin) in a LIGHT load soft-fails ONLY the monitors slice — prior monitors/policy/selection kept by identity, load resolves, wallpaper slice lands', async () => {
    const priorMonitors = [
      { monitorId: 'M-light50', volume: 0.5, userPaused: false, policyState: 'prior50', activeSource: { kind: 'photo_api' } },
    ] as never[];
    const priorPolicy = { 'M-light50': 'prior50' };
    const throwingEntry = (field: string) => {
      const entry: Record<string, unknown> = {
        monitorId: 'M-host13', volume: 0.4, userPaused: false, policyState: 'live13',
        activeSource: { kind: 'photo_api' },
      };
      Object.defineProperty(entry, field, {
        configurable: true, enumerable: true,
        get() { throw new Error(`${field} light getter exploded50`); },
      });
      return entry;
    };
    for (const field of ['policyState', 'volume']) {
      useAppStore.setState({
        monitors: priorMonitors as never,
        policyStateByMonitor: priorPolicy as never,
        selectedMonitorId: 'M-light50',
        wallpapers: [],
        loaded: false,
      });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'monitors_list') return [throwingEntry(field)];
        if (cmd === 'photo_get_status') return { filterMode: 'all', featuredOnly: false, unusedQueue: [], favoritePhotos: [], currentPhotoByMonitor: {}, cachedBytes: 0, maxCacheBytes: 1, historyCount: 0, blacklistCount: 0, isRefilling: false, rateLimitRemaining: 100, offline: false, showingCachedOnly: false };
        if (cmd === 'library_list_wallpapers') return [{ wallpaperId: 'workshop:light13', title: 'Light13', userProperties: {}, adjustments: {} }];
        if (cmd === 'settings_get') return { fpsCap: 30 };
        return null;
      });
      await useAppStore.getState().refreshAll({ light: true });
      expect(Object.is(useAppStore.getState().monitors, priorMonitors), `${field}: prior monitors by identity`).toBe(true);
      expect(useAppStore.getState().policyStateByMonitor).toBe(priorPolicy);
      expect(useAppStore.getState().selectedMonitorId).toBe('M-light50');
      expect(useAppStore.getState().loaded).toBe(true);
      expect(useAppStore.getState().wallpapers.some((w) => w.wallpaperId === 'workshop:light13')).toBe(true);
    }
  });

  it('synthesis hostile CONFIRMED base (round13): the confirmed settings object gains a throwing fpsCap getter AFTER the write seeds it; the landed write (both reads fail) RESOLVES via guarded-spread synthesis — fpsCap dropped, patch applied — and a later refused write rolls back to the safe synthesized copy', async () => {
    const baseSettings: Record<string, unknown> = { fpsCap: 30, qualityPreset: 'low', transitionType: 'crossfade' };
    useAppStore.setState({ settings: baseSettings as never });
    let releaseUpdate!: () => void;
    const updateGate = new Promise<void>((resolve) => { releaseUpdate = resolve; });
    let updates = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') {
        updates += 1;
        if (updates === 1) await updateGate;
        if (updates === 2) throw new Error('poison-check refused13');
        return null;
      }
      if (cmd === 'settings_get') throw new Error('verify down13');
      return null;
    });
    const writing = useAppStore.getState().updateSettings({ qualityPreset: 'high' } as never);
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'settings_update')).toBe(true));
    Object.defineProperty(baseSettings, 'fpsCap', {
      configurable: true, enumerable: true,
      get() { throw new Error('confirmed fpsCap exploded13'); },
    });
    releaseUpdate();
    await expect(writing).resolves.toBeUndefined();
    const synthesized = useAppStore.getState().settings as unknown as Record<string, unknown>;
    expect(synthesized.qualityPreset).toBe('high');
    expect(synthesized.transitionType).toBe('crossfade');
    expect('fpsCap' in synthesized).toBe(false);
    expect(() => synthesized.fpsCap).not.toThrow();
    await expect(useAppStore.getState().updateSettings({ fpsCap: 60 } as never)).rejects.toThrow('poison-check refused13');
    const rolledBack = useAppStore.getState().settings as unknown as Record<string, unknown>;
    expect(rolledBack.qualityPreset).toBe('high');
    expect('fpsCap' in rolledBack).toBe(false);
  });

  it('round-51 #94 disconnected-opener restore: the opener focused before mount is REMOVED while the dialog is open — close must not restore to the disconnected node (focus strands on <body>), and RECONNECTING the same node afterwards must not resurrect it as a stale fallback for a later dialog', async () => {
    const opener = document.createElement('button');
    opener.textContent = 'opener94';
    document.body.appendChild(opener);
    try {
      opener.focus();
      expect(document.activeElement).toBe(opener);
      const view = render(<Dialog onClose={() => {}} />);
      // Dialog took focus inside itself.
      expect(document.activeElement).not.toBe(opener);
      expect(document.activeElement?.textContent).toBe('first');
      // Disconnect the opener while the dialog is open.
      opener.remove();
      expect(opener.isConnected).toBe(false);
      // Close (unmount): restore must skip the disconnected opener.
      await act(async () => { view.unmount(); });
      expect(document.activeElement).toBe(document.body);
      expect(document.activeElement).not.toBe(opener);
      // Reconnect the SAME node (never focused again) and open a second
      // dialog from <body>: if the disconnected candidate had been kept
      // instead of cleared on read, the second close would restore to it.
      document.body.appendChild(opener);
      expect(opener.isConnected).toBe(true);
      expect(document.activeElement).toBe(document.body);
      const view2 = render(<Dialog onClose={() => {}} />);
      expect(document.activeElement?.textContent).toBe('first');
      await act(async () => { view2.unmount(); });
      expect(document.activeElement).not.toBe(opener);
      expect(document.activeElement).toBe(document.body);
    } finally {
      opener.remove();
    }
  });
});

describe('round-52 #94 focus-tracker legs', () => {
  const makeOpener = (label: string) => {
    const opener = document.createElement('button');
    opener.textContent = label;
    document.body.appendChild(opener);
    return opener;
  };

  it('tracker-event CLEAR isolation: a disconnected stored opener is cleared at an INSIDE-dialog focusin (before its early return) so a reconnect cannot resurrect it as the fallback; a CONNECTED stored opener survives the same inside focusin (fallback intact)', async () => {
    // Phase A — disconnected at the tracker event: cleared.
    const openerA = makeOpener('openerA52');
    try {
      openerA.focus();
      openerA.blur(); // tracker stores openerA; mount-time focus is <body>
      expect(document.activeElement).toBe(document.body);
      const view = render(<Dialog onClose={() => {}} />);
      expect(document.activeElement?.textContent).toBe('first');
      openerA.remove();
      expect(openerA.isConnected).toBe(false);
      // Inside-dialog focusin: the tracker clears the disconnected
      // stored opener BEFORE its inside-scope early return.
      const middle = view.getByText('middle') as HTMLElement;
      middle.focus();
      expect(document.activeElement).toBe(middle);
      document.body.appendChild(openerA); // reconnect the SAME node
      expect(openerA.isConnected).toBe(true);
      await act(async () => { view.unmount(); });
      // Mount-time previous was <body> (unusable): the fallback is the
      // tracker — cleared at the focusin, so focus strands on <body>
      // instead of resurrecting the reconnected opener.
      expect(document.activeElement).toBe(document.body);
      expect(document.activeElement).not.toBe(openerA);
    } finally { openerA.remove(); }
    // Phase B — connected at the tracker event: NOT cleared (isolation).
    const openerB = makeOpener('openerB52');
    try {
      openerB.focus();
      openerB.blur();
      const view = render(<Dialog onClose={() => {}} />);
      const middle = view.getByText('middle') as HTMLElement;
      middle.focus();
      expect(document.activeElement).toBe(middle);
      await act(async () => { view.unmount(); });
      // The inside focusin left the connected tracker entry alone:
      // the close fallback restores to openerB.
      expect(document.activeElement).toBe(openerB);
    } finally { openerB.remove(); }
  });

  it('Dialog POPOVER tracker leg: focus inside an out-of-tree popover whose invoker sits in the dialog is NOT stored as the outside opener — closing restores to the real tracker opener', async () => {
    const PopDialog: React.FC<{ onClose: () => void }> = ({ onClose }) => {
      const ref = useRef<HTMLDivElement>(null);
      useModalFocus(true, ref, onClose);
      return (
        <div ref={ref} role="dialog">
          <button type="button" popoverTarget="pop52x">open-pop52</button>
          <button type="button">middle</button>
        </div>
      );
    };
    const opener = makeOpener('openerPop52');
    const popover = document.createElement('div');
    popover.id = 'pop52x';
    popover.setAttribute('popover', 'auto');
    const popButton = document.createElement('button');
    popButton.textContent = 'popover-inside52';
    popover.appendChild(popButton);
    document.body.appendChild(popover);
    try {
      opener.focus();
      opener.blur(); // tracker=opener, mount focus <body>
      const view = render(<PopDialog onClose={() => {}} />);
      expect(document.activeElement?.textContent).toBe('open-pop52');
      // Focus inside the portaled popover (outside the dialog's flat
      // tree): gathered via the in-dialog invoker, so the tracker must
      // NOT adopt it as the outside opener.
      popButton.focus();
      expect(document.activeElement).toBe(popButton);
      popover.remove();
      await act(async () => { view.unmount(); });
      // Fallback is still the real opener, not the (removed) popover
      // button a tracker that stored it would have resurrected/cleared
      // to <body> over.
      expect(document.activeElement).toBe(opener);
    } finally {
      popover.remove();
      opener.remove();
    }
  });

  it('Dialog DIRECT-LAYER tracker leg: focus inside a direct escape-layer anchor (pushed via pushEscapeLayer) is NOT stored as the outside opener — closing restores to the real tracker opener', async () => {
    const { pushEscapeLayer, popEscapeLayer } = await import('../src/lib/escapeStack');
    const opener = makeOpener('openerLayer52');
    const anchor = document.createElement('div');
    const anchorButton = document.createElement('button');
    anchorButton.textContent = 'anchor-inside52';
    anchor.appendChild(anchorButton);
    document.body.appendChild(anchor);
    let token: symbol | undefined;
    try {
      opener.focus();
      opener.blur(); // tracker=opener, mount focus <body>
      const view = render(<Dialog onClose={() => {}} />);
      expect(document.activeElement?.textContent).toBe('first');
      // A direct layer (dropdown/menu pushed outside any modal scope):
      // focus inside its anchor territory is inside-layer focus, never
      // an outside opener for the tracker.
      token = pushEscapeLayer(anchor);
      anchorButton.focus();
      expect(document.activeElement).toBe(anchorButton);
      popEscapeLayer(token);
      token = undefined;
      anchor.remove();
      await act(async () => { view.unmount(); });
      expect(document.activeElement).toBe(opener);
    } finally {
      if (token) popEscapeLayer(token);
      anchor.remove();
      opener.remove();
    }
  });

  it('round-53 #94: Dialog POPOVER NON-TABBABLE containment — focus on a NON-TABBABLE (tabindex=-1) element inside the gathered popover still counts as inside (element containment, not tabbable-list membership), so the tracker never adopts it as the outside opener', async () => {
    const PopDialog: React.FC<{ onClose: () => void }> = ({ onClose }) => {
      const ref = useRef<HTMLDivElement>(null);
      useModalFocus(true, ref, onClose);
      return (
        <div ref={ref} role="dialog">
          <button type="button" popoverTarget="pop94x">open-pop94</button>
          <button type="button">middle94</button>
        </div>
      );
    };
    const opener = makeOpener('openerPop94');
    const popover = document.createElement('div');
    popover.id = 'pop94x';
    popover.setAttribute('popover', 'auto');
    // NON-TABBABLE but focusable: never in any tabbableIn list, so only
    // gathered-popover ELEMENT containment can count it as inside.
    const inside = document.createElement('div');
    inside.tabIndex = -1;
    inside.textContent = 'popover-nontabbable94';
    popover.appendChild(inside);
    document.body.appendChild(popover);
    try {
      opener.focus();
      opener.blur(); // tracker=opener, mount focus <body>
      const view = render(<PopDialog onClose={() => {}} />);
      expect(document.activeElement?.textContent).toBe('open-pop94');
      inside.focus();
      expect(document.activeElement).toBe(inside);
      popover.remove();
      await act(async () => { view.unmount(); });
      // Restores to the real opener — a tabbable-only containment check
      // would have stored `inside` and stranded focus on <body> here.
      expect(document.activeElement).toBe(opener);
    } finally {
      popover.remove();
      opener.remove();
    }
  });

  it('round-53 #94: Dialog DIRECT-LAYER aria-controls MULTI-IDREF — a direct layer anchored inside the dialog extends its territory to EVERY menu in the anchor\'s whitespace-separated aria-controls list (both ids, sloppy spacing), so focus in the second listed menu is inside focus, never the outside opener', async () => {
    const { pushEscapeLayer, popEscapeLayer } = await import('../src/lib/escapeStack');
    const opener = makeOpener('openerAria94');
    const menuA = document.createElement('div');
    menuA.id = 'menuA94';
    const btnA = document.createElement('button');
    btnA.textContent = 'menu-a-btn94';
    menuA.appendChild(btnA);
    const menuB = document.createElement('div');
    menuB.id = 'menuB94';
    const btnB = document.createElement('button');
    btnB.textContent = 'menu-b-btn94';
    menuB.appendChild(btnB);
    document.body.appendChild(menuA);
    document.body.appendChild(menuB);
    let anchorEl: HTMLDivElement | null = null;
    const AriaDialog: React.FC<{ onClose: () => void }> = ({ onClose }) => {
      const ref = useRef<HTMLDivElement>(null);
      useModalFocus(true, ref, onClose);
      return (
        <div ref={ref} role="dialog">
          <div
            ref={(el) => { anchorEl = el; }}
            aria-controls={'  menuA94\tmenuB94  '}
          >
            <button type="button">anchor-btn94</button>
          </div>
          <button type="button">middle94b</button>
        </div>
      );
    };
    let token: symbol | undefined;
    try {
      opener.focus();
      opener.blur(); // tracker=opener, mount focus <body>
      const view = render(<AriaDialog onClose={() => {}} />);
      expect(document.activeElement?.textContent).toBe('anchor-btn94');
      expect(anchorEl).toBeTruthy();
      token = pushEscapeLayer(anchorEl!);
      // First listed menu: inside via the anchor's aria-controls territory.
      btnA.focus();
      expect(document.activeElement).toBe(btnA);
      // Second listed menu (multi-IDREF tail): equally inside.
      btnB.focus();
      expect(document.activeElement).toBe(btnB);
      popEscapeLayer(token);
      token = undefined;
      menuA.remove();
      menuB.remove();
      await act(async () => { view.unmount(); });
      expect(document.activeElement).toBe(opener);
    } finally {
      if (token) popEscapeLayer(token);
      menuA.remove();
      menuB.remove();
      opener.remove();
    }
  });

  it('round-55 #94: popover TAB-CYCLING over the GATHERED list — the portaled popover items splice in AFTER their trigger ([trigger, popA, popB, middle]): portaled Tabs always step explicitly to the next/prev gathered item (claimed even mid-list), the dialog-internal edges wrap (middle Tab → trigger, trigger Shift+Tab → middle), a non-edge internal Tab stays unclaimed, and the body pull-in targets the gathered edges', () => {
    const PopDialog: React.FC<{ onClose: () => void }> = ({ onClose }) => {
      const ref = useRef<HTMLDivElement>(null);
      useModalFocus(true, ref, onClose);
      return (
        <div ref={ref} role="dialog">
          <button type="button" popoverTarget="pop55cycle">trigger55</button>
          <button type="button">middle55</button>
        </div>
      );
    };
    const popover = document.createElement('div');
    popover.id = 'pop55cycle';
    popover.setAttribute('popover', 'auto');
    const popA = document.createElement('button');
    popA.textContent = 'pop-a55';
    const popB = document.createElement('button');
    popB.textContent = 'pop-b55';
    popover.append(popA, popB);
    document.body.appendChild(popover);
    try {
      const view = render(<PopDialog onClose={() => {}} />);
      const trigger = view.getByText('trigger55') as HTMLElement;
      const middle = view.getByText('middle55') as HTMLElement;
      // Portaled steps are ALWAYS claimed (the browser default would follow
      // the popover's body DOM order out of the dialog): popA → popB → middle.
      popA.focus();
      expect(document.activeElement).toBe(popA);
      expect(fireEvent.keyDown(document, { key: 'Tab' })).toBe(false);
      expect(document.activeElement).toBe(popB);
      expect(fireEvent.keyDown(document, { key: 'Tab' })).toBe(false);
      expect(document.activeElement).toBe(middle);
      // Reverse portaled steps likewise: popB Shift+Tab → popA, popA → trigger.
      popB.focus();
      expect(fireEvent.keyDown(document, { key: 'Tab', shiftKey: true })).toBe(false);
      expect(document.activeElement).toBe(popA);
      expect(fireEvent.keyDown(document, { key: 'Tab', shiftKey: true })).toBe(false);
      expect(document.activeElement).toBe(trigger);
      // Dialog-internal edges wrap over the WHOLE gathered list.
      middle.focus();
      expect(fireEvent.keyDown(document, { key: 'Tab' })).toBe(false);
      expect(document.activeElement).toBe(trigger);
      expect(fireEvent.keyDown(document, { key: 'Tab', shiftKey: true })).toBe(false);
      expect(document.activeElement).toBe(middle);
      // Non-edge internal Tab stays unclaimed for the browser order.
      trigger.focus();
      expect(fireEvent.keyDown(document, { key: 'Tab' })).toBe(true);
      expect(document.activeElement).toBe(trigger);
      // Body pull-in targets the gathered edges (first=trigger, last=middle).
      (document.activeElement as HTMLElement).blur();
      expect(document.activeElement).toBe(document.body);
      expect(fireEvent.keyDown(document, { key: 'Tab' })).toBe(false);
      expect(document.activeElement).toBe(trigger);
      (document.activeElement as HTMLElement).blur();
      expect(fireEvent.keyDown(document, { key: 'Tab', shiftKey: true })).toBe(false);
      expect(document.activeElement).toBe(middle);
      cleanup();
    } finally {
      popover.remove();
    }
  });

  it('round-55 #94: PENDING-ROOT scan — focus inside a not-yet-registered modal dialog root (role=dialog + aria-modal, incl. multi-token role + case-variant aria-modal) counts as INSIDE focus (never the tracker opener), while a role=dialog root WITHOUT aria-modal is not a modal stop and its button IS adopted as the opener', async () => {
    const pendingDialog = (attrs: Record<string, string>, label: string) => {
      const root = document.createElement('div');
      for (const [k, v] of Object.entries(attrs)) root.setAttribute(k, v);
      const btn = document.createElement('button');
      btn.textContent = label;
      root.appendChild(btn);
      document.body.appendChild(root);
      return { root, btn };
    };
    // Positive twin: plain modal stop counts inside.
    {
      const opener = makeOpener('openerPend55a');
      const { root, btn } = pendingDialog({ role: 'dialog', 'aria-modal': 'true' }, 'pending-inside55a');
      try {
        opener.focus();
        opener.blur(); // tracker=opener
        const view = render(<Dialog onClose={() => {}} />);
        btn.focus();
        expect(document.activeElement).toBe(btn);
        root.remove();
        await act(async () => { view.unmount(); });
        expect(document.activeElement).toBe(opener); // pending button never adopted
      } finally {
        root.remove();
        opener.remove();
      }
    }
    // Multi-token role: an UNRECOGNIZED first token is skipped (dialog
    // wins) and case-variant aria-modal="TRUE" still counts → modal stop.
    {
      const opener = makeOpener('openerPend55b');
      const { root, btn } = pendingDialog({ role: 'nonsense dialog', 'aria-modal': 'TRUE' }, 'pending-inside55b');
      try {
        opener.focus();
        opener.blur();
        const view = render(<Dialog onClose={() => {}} />);
        btn.focus();
        expect(document.activeElement).toBe(btn);
        root.remove();
        await act(async () => { view.unmount(); });
        expect(document.activeElement).toBe(opener);
      } finally {
        root.remove();
        opener.remove();
      }
    }
    // Recognized non-dialog FIRST token is authoritative: role="banner
    // dialog" classifies as banner, NOT a modal stop — its button is
    // adopted as the opener despite aria-modal.
    {
      const opener = makeOpener('openerPend55d');
      const { root, btn } = pendingDialog({ role: 'banner dialog', 'aria-modal': 'true' }, 'pending-banner55d');
      try {
        opener.focus();
        opener.blur();
        const view = render(<Dialog onClose={() => {}} />);
        btn.focus();
        expect(document.activeElement).toBe(btn);
        await act(async () => { view.unmount(); });
        expect(document.activeElement).toBe(btn); // adopted (banner is not a stop)
      } finally {
        root.remove();
        opener.remove();
      }
    }
    // Negative twin: role=dialog without aria-modal is NOT a stop — the
    // scan skips it, so its button is adopted as the outside opener and
    // the unmount restore lands on it.
    {
      const opener = makeOpener('openerPend55c');
      const { root, btn } = pendingDialog({ role: 'dialog' }, 'pending-outside55c');
      try {
        opener.focus();
        opener.blur();
        const view = render(<Dialog onClose={() => {}} />);
        btn.focus();
        expect(document.activeElement).toBe(btn);
        await act(async () => { view.unmount(); });
        expect(document.activeElement).toBe(btn); // adopted opener wins the restore
      } finally {
        root.remove();
        opener.remove();
      }
    }
  });

  it('round-56 #94 tracker focus-THROW-then-HEAL leg: a tracker candidate whose focus() THROWS at unmount restore is cleared (no escape, focus strands on <body> instead of re-throwing at every later restore); after healing its focus(), a fresh dialog tracks it again and the restore lands on it', async () => {
    const opener = makeOpener('openerThrowHeal56');
    try {
      opener.focus();
      opener.blur(); // tracker = opener; mount-time focus is <body>
      expect(document.activeElement).toBe(document.body);
      const view = render(<Dialog onClose={() => {}} />);
      expect(document.activeElement?.textContent).toBe('first');
      // Poison ONLY the tracker candidate's focus for this restore.
      let throwCalls = 0;
      (opener as unknown as Record<string, unknown>).focus = () => {
        throwCalls += 1;
        throw new Error('tracker focus exploded56');
      };
      await act(async () => { view.unmount(); }); // must not throw out of cleanup
      expect(throwCalls).toBe(1);
      expect(document.activeElement).toBe(document.body); // cleared candidate: no resurrection, no escape
      expect(document.activeElement).not.toBe(opener);
      // Heal: drop the own throwing focus (prototype focus returns).
      delete (opener as unknown as Record<string, unknown>).focus;
      opener.focus();
      expect(document.activeElement).toBe(opener); // heal precondition: focus works again
      opener.blur(); // tracker re-stores the healed opener
      const view2 = render(<Dialog onClose={() => {}} />);
      expect(document.activeElement?.textContent).toBe('first');
      await act(async () => { view2.unmount(); });
      expect(document.activeElement).toBe(opener); // healed restore lands
    } finally {
      delete (opener as unknown as Record<string, unknown>).focus;
      opener.remove();
    }
  });

  it('round-56 #94 scroll-stop fixture + nested-throw leg: nested overflow scrollers — the INNER scroller (no tabbable descendants) is the tab stop and suppresses the outer; a hostile descendant (throwing matches/tabIndex reads) inside the inner scroller neither aborts the gather nor suppresses the inner stop; a lone scroller is itself the first stop', async () => {
    const ScrollDialog: React.FC<{ hostile?: boolean }> = ({ hostile }) => {
      const ref = useRef<HTMLDivElement>(null);
      useModalFocus(true, ref, () => {});
      return (
        <div ref={ref} role="dialog">
          <div data-outer-scroll>
            <div data-inner-scroll>
              <span>scroller text56</span>
              {hostile ? <HostileButton /> : null}
            </div>
          </div>
          <button>middle56</button>
          <button>last56</button>
        </div>
      );
    };
    const HostileButton: React.FC = () => {
      const ref = useRef<HTMLButtonElement>(null);
      // Rendered normally; the test poisons its reads after mount via effect-free inline props below.
      return <button ref={ref} type="button">hostile56</button>;
    };
    // jsdom cannot focus a no-tabindex div (Chrome can focus a scroll
    // container), so the fixture spies on focus() ATTEMPTS: wrap/pull-in
    // target selection is observable as which element's focus() the trap
    // calls, even though the attempt cannot land in jsdom.
    const poisonScrollers = (container: HTMLElement, hostile: boolean) => {
      const outer = container.querySelector('[data-outer-scroll]') as HTMLElement;
      const inner = container.querySelector('[data-inner-scroll]') as HTMLElement;
      const focusCalls: HTMLElement[] = [];
      for (const el of [outer, inner]) {
        el.style.overflow = 'auto';
        el.style.overflowY = 'auto';
        Object.defineProperties(el, {
          scrollHeight: { configurable: true, get: () => 1000 },
          clientHeight: { configurable: true, get: () => 100 },
          scrollWidth: { configurable: true, get: () => 0 },
          clientWidth: { configurable: true, get: () => 100 },
        });
        el.focus = () => { focusCalls.push(el); };
      }
      if (hostile) {
        const btn = inner.querySelector('button') as HTMLElement;
        btn.matches = () => { throw new Error('hostile matches exploded56'); };
        Object.defineProperty(btn, 'tabIndex', {
          configurable: true,
          get() { throw new Error('hostile tabIndex exploded56'); },
        });
      }
      return { outer, inner, focusCalls };
    };
    // Phase A — nested scrollers, no hostile descendant: inner is the
    // first stop (pull-in from <body> targets inner, never outer);
    // Shift+Tab from <body> wraps to the last real button.
    {
      const view = render(<ScrollDialog />);
      const { outer, inner, focusCalls } = poisonScrollers(view.container, false);
      expect(inner).toBeTruthy();
      (document.activeElement as HTMLElement)?.blur();
      expect(document.activeElement).toBe(document.body);
      fireEvent.keyDown(document, { key: 'Tab' });
      expect(focusCalls).toEqual([inner]); // outer suppressed by the inner stop
      expect(focusCalls).not.toContain(outer);
      focusCalls.length = 0;
      fireEvent.keyDown(document, { key: 'Tab', shiftKey: true });
      expect(document.activeElement).toBe(view.getByText('last56')); // reverse wrap end
      await act(async () => { view.unmount(); });
    }
    // Phase B — hostile descendant inside the inner scroller: gather
    // survives (no throw escapes), inner remains the pull-in target.
    {
      const view = render(<ScrollDialog hostile />);
      const { inner, focusCalls } = poisonScrollers(view.container, true);
      (document.activeElement as HTMLElement)?.blur();
      expect(document.activeElement).toBe(document.body);
      expect(() => fireEvent.keyDown(document, { key: 'Tab' })).not.toThrow();
      expect(focusCalls).toEqual([inner]);
      await act(async () => { view.unmount(); });
    }
    // Phase C — lone scroller (no nested stop, no tabbable descendants):
    // the scroller itself is the first stop.
    {
      const LoneScrollDialog: React.FC = () => {
        const ref = useRef<HTMLDivElement>(null);
        useModalFocus(true, ref, () => {});
        return (
          <div ref={ref} role="dialog">
            <div data-lone-scroll><span>lone56</span></div>
            <button>only56</button>
          </div>
        );
      };
      const view = render(<LoneScrollDialog />);
      const lone = view.container.querySelector('[data-lone-scroll]') as HTMLElement;
      lone.style.overflow = 'auto';
      lone.style.overflowY = 'auto';
      Object.defineProperties(lone, {
        scrollHeight: { configurable: true, get: () => 1000 },
        clientHeight: { configurable: true, get: () => 100 },
        scrollWidth: { configurable: true, get: () => 0 },
        clientWidth: { configurable: true, get: () => 100 },
      });
      const loneFocusCalls: HTMLElement[] = [];
      lone.focus = () => { loneFocusCalls.push(lone); };
      (document.activeElement as HTMLElement)?.blur();
      expect(document.activeElement).toBe(document.body);
      fireEvent.keyDown(document, { key: 'Tab' });
      expect(loneFocusCalls).toEqual([lone]);
      await act(async () => { view.unmount(); });
    }
  });
});

describe('round-56 #94 landed-epoch twin (round13)', () => {
  const summary56 = {
    settings: true, hotkeysSkipped: false, autostartSkipped: false, refreshFailures: [],
    playlists: 0, favorites: 0, wallpapers: 0, missingWorkshopIds: [],
  };
  it('fresher non-write landing during the gated read suppresses publish in all three arms (success / rollback / synthesis): a backup-import commit (settingsLandedSeq bump) during the gated verify/rollback read keeps the stale snapshot from publishing over the fresher local settings, while each arm still resolves correctly', async () => {
    // Phase A — SUCCESS read gated.
    {
      useAppStore.setState({ settings: { fpsCap: 30, transitionType: 'keep-trans56' } as never });
      let gets = 0;
      let releaseVerify!: (v: unknown) => void;
      const verifyGate = new Promise<unknown>((resolve) => { releaseVerify = resolve; });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null;
        if (cmd === 'backup_import') return summary56;
        if (cmd === 'settings_get') {
          gets += 1;
          if (gets === 1) return verifyGate;
          return { fpsCap: 120, transitionType: 'restored-trans56' };
        }
        return null;
      });
      const write = useAppStore.getState().updateSettings({ fpsCap: 60 } as never);
      await vi.waitFor(() => expect(gets).toBe(1));
      await useAppStore.getState().importBackup('/tmp/restore56.json');
      releaseVerify({ fpsCap: 60, transitionType: 'stale-trans56' });
      await expect(write).resolves.toBeUndefined();
      expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, transitionType: 'keep-trans56' });
    }
    // Phase B — ROLLBACK re-read gated (verify rejects first).
    {
      useAppStore.setState({ settings: { fpsCap: 30, transitionType: 'keep-trans56' } as never });
      let gets = 0;
      let releaseRollback!: (v: unknown) => void;
      const rollbackGate = new Promise<unknown>((resolve) => { releaseRollback = resolve; });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null;
        if (cmd === 'backup_import') return summary56;
        if (cmd === 'settings_get') {
          gets += 1;
          if (gets === 1) throw new Error('verify down56-B13');
          if (gets === 2) return rollbackGate;
          return { fpsCap: 120, transitionType: 'restored-trans56' };
        }
        return null;
      });
      const write = useAppStore.getState().updateSettings({ fpsCap: 60 } as never);
      await vi.waitFor(() => expect(gets).toBe(2));
      await useAppStore.getState().importBackup('/tmp/restore56.json');
      releaseRollback({ fpsCap: 60, transitionType: 'stale-trans56' });
      await expect(write).resolves.toBeUndefined();
      expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, transitionType: 'keep-trans56' });
    }
    // Phase C — SYNTHESIS (both reads fail; import lands during rollback).
    {
      useAppStore.setState({ settings: { fpsCap: 30, transitionType: 'keep-trans56' } as never });
      let gets = 0;
      let rejectRollback!: (e: unknown) => void;
      const rollbackGate = new Promise<unknown>((_resolve, reject) => { rejectRollback = reject; });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null;
        if (cmd === 'backup_import') return summary56;
        if (cmd === 'settings_get') {
          gets += 1;
          if (gets === 1) throw new Error('verify down56-C13');
          if (gets === 2) return rollbackGate;
          return { fpsCap: 120, transitionType: 'restored-trans56' };
        }
        return null;
      });
      const write = useAppStore.getState().updateSettings({ fpsCap: 60 } as never);
      await vi.waitFor(() => expect(gets).toBe(2));
      await useAppStore.getState().importBackup('/tmp/restore56.json');
      rejectRollback(new Error('rollback down56-C13'));
      await expect(write).resolves.toBeUndefined();
      expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, transitionType: 'keep-trans56' });
    }
  });
});
