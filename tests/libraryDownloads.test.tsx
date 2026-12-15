// @vitest-environment jsdom
// tests/libraryDownloads.test.tsx — Workshop downloads appear in the Library, grayed out with a
// progress bar, and can be cancelled, retried or dismissed there (issue #5).
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { installBrowserPreviewMocksIfNeeded } from '../src/dev/mockTauri';
import { invoke } from '@tauri-apps/api/core';
import { App } from '../src/App';
import { DownloadCard, isDownloadRetrying } from '../src/components/WallpaperCard';
import { useAppStore } from '../src/store/useAppStore';
import { useFeedback } from '../src/store/feedback';

const initial = useAppStore.getState();

beforeAll(async () => {
  vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(
    () => new Proxy({}, { get: (_t, prop) => (prop === 'createRadialGradient' ? () => ({ addColorStop() {} }) : () => {}) }) as never
  );
  installBrowserPreviewMocksIfNeeded();
  // Sign the singleton preview backend in (credentials + immediate 2FA):
  // steam-source downloads now correctly refuse signed-out (Rust parity).
  const login = invoke('steam_login_credentials', { username: 'ian', password: 'secret' });
  await invoke('steam_submit_2fa_code', { code: '12345' });
  await login;
});

afterEach(() => {
  cleanup();
  localStorage.clear();
  // Round-38 #14: clear confirmQueue too — a queued confirm must not leak.
  useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
  useAppStore.setState(initial, true);
});

const openApp = async () => {
  await act(async () => { render(<App />); });
  await screen.findByRole('button', { name: 'Details for Neon Rain City' });
};

describe('Library downloads', () => {
  it('shows a running download as a grayed-out card with its progress', async () => {
    await openApp();
    act(() => {
      useAppStore.setState({
        downloadsById: {
          '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 42.6, state: 'downloading', previewUrl: 'https://example.com/p.jpg' },
          '456': { workshopId: '456', title: 'Done Already', progressPercent: 100, state: 'completed' },
        },
      });
    });
    const bar = await screen.findByRole('progressbar', { name: 'Downloading Aurora Peaks' });
    expect(bar.getAttribute('aria-valuenow')).toBe('43');
    const card = bar.closest('article')!;
    expect(card.className).toContain('is-downloading');
    expect(within(card).getByText('Downloading 43%')).toBeTruthy();
    expect(card.querySelector('img')?.getAttribute('src')).toBe('https://example.com/p.jpg');
    // Finished downloads are already library items, not download cards.
    expect(screen.queryByText('Done Already')).toBeNull();
    // A download card cannot be set as the wallpaper.
    expect(within(card).queryByRole('button', { name: /Set as wallpaper/ })).toBeNull();
  });

  it('hides download cards outside the All filter and when the search does not match', async () => {
    await openApp();
    act(() => {
      useAppStore.setState({ downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 5, state: 'downloading' } } });
    });
    expect(await screen.findByText('Aurora Peaks')).toBeTruthy();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Videos' })); });
    await vi.waitFor(() => expect(screen.queryByText('Aurora Peaks')).toBeNull());
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'All' })); });
    expect(await screen.findByText('Aurora Peaks')).toBeTruthy();
    await act(async () => { fireEvent.change(screen.getByRole('textbox', { name: 'Search library' }), { target: { value: 'neon' } }); });
    await vi.waitFor(() => expect(screen.queryByText('Aurora Peaks')).toBeNull());
    await act(async () => { fireEvent.change(screen.getByRole('textbox', { name: 'Search library' }), { target: { value: 'auro' } }); });
    expect(await screen.findByText('Aurora Peaks')).toBeTruthy();
    // Searching by the Workshop ID surfaces the download too (title does not
    // contain '123'), and a non-matching id hides it again.
    await act(async () => { fireEvent.change(screen.getByRole('textbox', { name: 'Search library' }), { target: { value: '123' } }); });
    expect(await screen.findByText('Aurora Peaks')).toBeTruthy();
    await act(async () => { fireEvent.change(screen.getByRole('textbox', { name: 'Search library' }), { target: { value: '999' } }); });
    await vi.waitFor(() => expect(screen.queryByText('Aurora Peaks')).toBeNull());
  });

  it('a failed download offers Retry and Dismiss', async () => {
    await openApp();
    const attempts: string[] = [];
    const realDownload = useAppStore.getState().downloadWorkshopItem;
    // Round-54 #92: recording-wrapper leg wrapped so the wrapper restores
    // (identity-verified) in finally on any assert throw.
    try {
    useAppStore.setState({
      downloadWorkshopItem: async (id) => { attempts.push(id); return realDownload(id); },
    });
    // A VALID Workshop id (the parser requires 6–12 digits): the old
    // 3-digit '123' seed made the real backend reject the retry outright,
    // so the "attempt" below never actually restarted anything.
    const RETRY_ID = '123456';
    act(() => {
      useAppStore.setState({ downloadsById: { [RETRY_ID]: { workshopId: RETRY_ID, title: 'Aurora Peaks', progressPercent: 30, state: 'error', error: 'No space left' } } });
    });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    expect(card.className).toContain('is-failed');
    expect(within(card).getByText('No space left')).toBeTruthy();
    await act(async () => { fireEvent.click(within(card).getByRole('button', { name: /^Retry download:/ })); });
    expect(attempts).toEqual([RETRY_ID]);
    // Prove the retry actually RESTARTED the download in the mock backend:
    // its first progress step flips the entry back to 'downloading'. (The
    // old assertion stopped at the wrapper call, which a rejected parse
    // also satisfied.)
    await vi.waitFor(() => expect(useAppStore.getState().downloadsById[RETRY_ID]?.state).toBe('downloading'));
    // Stop the mock's remaining progress steps so they cannot leak into
    // the legs below (which re-seed downloadsById wholesale).
    await act(async () => { await useAppStore.getState().cancelWorkshopDownload(RETRY_ID); });
    // The retry restarts the download in the mock backend, whose progress steps
    // arrive on timers; re-seed the failure so Dismiss is what removes it below.
    await act(async () => {
      useAppStore.setState({ downloadsById: { '456': { workshopId: '456', title: 'Broken Peaks', progressPercent: 30, state: 'error', error: 'No space left' } } });
    });
    const failed = (await screen.findByText('Broken Peaks')).closest('article')!;
    // UNFOCUSED-dismiss no-steal leg first: focus sits on a real control
    // (the All filter) while Dismiss is clicked programmatically — the
    // card unmounts, but focus RECOVERY must not steal focus to Search
    // (it only reclaims focus actually lost to <body>).
    const allFilter = screen.getByRole('button', { name: 'All' });
    allFilter.focus();
    expect(document.activeElement).toBe(allFilter);
    await act(async () => { fireEvent.click(within(failed).getByRole('button', { name: /^Dismiss download:/ })); });
    expect(screen.queryByText('Broken Peaks')).toBeNull();
    expect(useAppStore.getState().downloadsById['456']).toBeUndefined();
    expect(document.activeElement).toBe(allFilter);
    expect(document.activeElement).not.toBe(screen.getByRole('textbox', { name: 'Search library' }));
    // BODY-focus leg: focus on <body> itself (blur the All filter first)
    // while Dismiss is clicked programmatically — recovery may only reclaim
    // focus lost FROM the card, so even after flushed rAF frames it must
    // NOT steal focus from <body> to Search.
    await act(async () => {
      useAppStore.setState({ downloadsById: { '456': { workshopId: '456', title: 'Broken Peaks', progressPercent: 30, state: 'error', error: 'No space left' } } });
    });
    const failedBody = (await screen.findByText('Broken Peaks')).closest('article')!;
    allFilter.blur();
    expect(document.activeElement).toBe(document.body);
    await act(async () => { fireEvent.click(within(failedBody).getByRole('button', { name: /^Dismiss download:/ })); });
    expect(screen.queryByText('Broken Peaks')).toBeNull();
    expect(useAppStore.getState().downloadsById['456']).toBeUndefined();
    await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    expect(document.activeElement).toBe(document.body);
    expect(document.activeElement).not.toBe(screen.getByRole('textbox', { name: 'Search library' }));
    // Re-seed the same failure for the FOCUSED-dismiss leg below.
    await act(async () => {
      useAppStore.setState({ downloadsById: { '456': { workshopId: '456', title: 'Broken Peaks', progressPercent: 30, state: 'error', error: 'No space left' } } });
    });
    const failedAgain = (await screen.findByText('Broken Peaks')).closest('article')!;
    // Focus Dismiss first: dismissing unmounts the focused button, so focus
    // must be RECOVERED to the Search box (not dropped on <body>) — asserted
    // after the click below, with the pre-click focus pinned here so the
    // recovery cannot pass vacuously from focus never having been on Dismiss.
    const dismissBtn = within(failedAgain).getByRole('button', { name: /^Dismiss download:/ }) as HTMLButtonElement;
    dismissBtn.focus();
    expect(document.activeElement).toBe(dismissBtn);
    await act(async () => { fireEvent.click(dismissBtn); });
    expect(screen.queryByText('Broken Peaks')).toBeNull();
    expect(useAppStore.getState().downloadsById['456']).toBeUndefined();
    expect(document.activeElement).toBe(screen.getByRole('textbox', { name: 'Search library' }));
    } finally {
      try { await act(async () => { useAppStore.setState({ downloadWorkshopItem: realDownload }); }); } catch { /* keep restoring */ }
      expect(useAppStore.getState().downloadWorkshopItem).toBe(realDownload);
    }
  });
});

  it('a FOCUSED downloading→error flip retains focus on the card action (now Retry, never <body>); a focused Dismiss unmounting on the reverse flip recovers to Search', async () => {
    await openApp();
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    // Negative control first: focus sits on a real control (the All filter)
    // when the flip lands — recovery must NOT steal it (it only reclaims
    // focus actually lost to <body>).
    act(() => {
      useAppStore.setState({ downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'downloading' } } });
    });
    const downloading = (await screen.findByText('Aurora Peaks')).closest('article')!;
    const allFilter = screen.getByRole('button', { name: 'All' });
    allFilter.focus();
    expect(document.activeElement).toBe(allFilter);
    await act(async () => {
      useAppStore.setState({ downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'error', error: 'Network died' } } });
    });
    expect(within(downloading).getByRole('button', { name: /^Retry download:/ })).toBeTruthy();
    expect(document.activeElement).toBe(allFilter);
    // Focused flip: focus the card's Cancel button while downloading (pinned
    // precondition, so the assertion cannot pass vacuously from focus never
    // having been on Cancel), then flip downloading→error. The action
    // button becomes Retry in the SAME DOM node (React reuses it in place),
    // so focus is RETAINED on the card's primary action — it must never be
    // lost to <body>, and the transition effect must not steal it to Search.
    await act(async () => {
      useAppStore.setState({ downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'downloading' } } });
    });
    const cancelBtn = within(downloading).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
    cancelBtn.focus();
    expect(document.activeElement).toBe(cancelBtn);
    await act(async () => {
      useAppStore.setState({ downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'error', error: 'Network died' } } });
    });
    expect(within(downloading).getByRole('button', { name: /^Retry download:/ })).toBeTruthy();
    expect(within(downloading).queryByRole('button', { name: 'Cancel download: Aurora Peaks' })).toBeNull();
    expect(document.activeElement).toBe(cancelBtn);
    expect(cancelBtn.textContent).toBe('Retry');
    expect(document.activeElement).not.toBe(document.body);
    expect(document.activeElement).not.toBe(searchBox);
    // Reverse flip with the SECOND button (Dismiss) focused: Dismiss
    // genuinely unmounts (downloading renders only Cancel), focus drops to
    // <body>, and the downloadsById transition effect recovers it to Search.
    const dismissBtn = within(downloading).getByRole('button', { name: /^Dismiss download:/ }) as HTMLButtonElement;
    dismissBtn.focus();
    expect(document.activeElement).toBe(dismissBtn);
    await act(async () => {
      useAppStore.setState({ downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'downloading' } } });
    });
    expect(within(downloading).getByRole('button', { name: 'Cancel download: Aurora Peaks' })).toBeTruthy();
    expect(within(downloading).queryByRole('button', { name: /^Dismiss download:/ })).toBeNull();
    await vi.waitFor(() => expect(document.activeElement).toBe(searchBox));
  });

  it('cancels from the Library card optimistically and resets when the backend has no such download', async () => {
    await openApp();
    let releaseCancel!: () => void;
    const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
    const cancelCalls: string[] = [];
    useAppStore.setState({
      cancelWorkshopDownload: async (id: string) => { cancelCalls.push(id); await cancelGate; return false; },
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 5, state: 'downloading' } },
    });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    // Establish focus on the Cancel button FIRST (as a real click would):
    // disabling it mid-flight drops focus to <body>, and only then may the
    // settle-time recovery reclaim it to Search (asserted below).
    const cancelBtn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
    cancelBtn.focus();
    expect(document.activeElement).toBe(cancelBtn);
    fireEvent.click(cancelBtn);
    // A real browser drops focus to <body> when the focused button disables;
    // jsdom keeps it on the disabled element, so simulate the spec drop.
    // (jsdom blur() is a no-op on the now-disabled button, so drop focus
    // via an enabled control to reach the same <body> state.)
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    searchBox.focus();
    searchBox.blur();
    expect(document.activeElement).toBe(document.body);
    // Optimistic: the card shows Cancelling… (inert) before the backend answers.
    const cancelling = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
    expect(cancelling.textContent).toBe('Cancelling…');
    expect(cancelling.disabled).toBe(true);
    expect(cancelCalls).toEqual(['123']);
    await act(async () => { releaseCancel(); });
    // Not-found (false): the Cancelling… mark resets and the user is told.
    await vi.waitFor(() => {
      const btn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
      expect(btn.textContent).toBe('Cancel download');
      expect(btn.disabled).toBe(false);
    });
    expect(useFeedback.getState().toasts.some((t) => t.message.includes('not running yet'))).toBe(true);
    // Disabling the focused Cancel button dropped focus to <body>; once the
    // cancel settles (not-found path), focus recovery lands on the Search box
    // instead of staying lost.
    await vi.waitFor(() => expect(document.activeElement).toBe(screen.getByRole('textbox', { name: 'Search library' })));
  });

  it('cancel settle does NOT steal focus when the user tabbed away mid-flight', async () => {
    await openApp();
    let releaseCancel!: () => void;
    const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
    useAppStore.setState({
      cancelWorkshopDownload: async () => { await cancelGate; return false; },
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 5, state: 'downloading' } },
    });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    const cancelBtn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
    cancelBtn.focus();
    expect(document.activeElement).toBe(cancelBtn);
    await act(async () => { fireEvent.click(cancelBtn); });
    expect(cancelBtn.disabled).toBe(true);
    // Mid-flight, the user tabs away to a real control (the All filter).
    const allFilter = screen.getByRole('button', { name: 'All' });
    allFilter.focus();
    expect(document.activeElement).toBe(allFilter);
    await act(async () => { releaseCancel(); });
    // Settle (not-found reset) processed…
    await vi.waitFor(() => {
      const btn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
      expect(btn.textContent).toBe('Cancel download');
      expect(btn.disabled).toBe(false);
    });
    // Flush a frame before asserting: focus recovery is rAF-scheduled, so
    // asserting in the same microtask turn could pass spuriously before a
    // steal had any chance to happen.
    await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    // …but focus recovery only reclaims focus lost to <body>: it must NOT
    // steal from the control the user moved to during the flight.
    expect(document.activeElement).toBe(allFilter);
  });

  it('a cancel initiated from <body> (focus never in the card) does NOT steal focus on settle', async () => {
    await openApp();
    let releaseCancel!: () => void;
    const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
    useAppStore.setState({
      cancelWorkshopDownload: async () => { await cancelGate; return false; },
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 5, state: 'downloading' } },
    });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    // Initiate with focus on <body> — never in the download card (the
    // had-focus-at-initiation record is false, so settle recovery must
    // not reclaim to Search; a recovery keyed only on "focus is on body
    // at settle" would steal here).
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    searchBox.focus();
    searchBox.blur();
    expect(document.activeElement).toBe(document.body);
    const cancelBtn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
    await act(async () => { fireEvent.click(cancelBtn); });
    await vi.waitFor(() => expect(cancelBtn.disabled).toBe(true));
    expect(document.activeElement).toBe(document.body);
    await act(async () => { releaseCancel(); });
    await vi.waitFor(() => {
      const btn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
      expect(btn.textContent).toBe('Cancel download');
      expect(btn.disabled).toBe(false);
    });
    await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    expect(document.activeElement).toBe(document.body);
    expect(document.activeElement).not.toBe(searchBox);
  });

  it('pointer-away to a NON-FOCUSABLE outside element mid-cancel-flight cancels settle recovery (focus stays on <body>)', async () => {
    await openApp();
    let releaseCancel!: () => void;
    const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
    useAppStore.setState({
      cancelWorkshopDownload: async () => { await cancelGate; return false; },
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 5, state: 'downloading' } },
    });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    const cancelBtn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
    cancelBtn.focus();
    expect(document.activeElement).toBe(cancelBtn);
    await act(async () => { fireEvent.click(cancelBtn); });
    // The disable-drop to <body> (had-focus at initiation is true, so
    // recovery WOULD reclaim to Search — the control leg at the top of
    // this file proves it does)…
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    searchBox.focus();
    searchBox.blur();
    expect(document.activeElement).toBe(document.body);
    // …but a pointerdown on a NON-FOCUSABLE outside element during the
    // flight registers an away with NO focusin to observe: recovery must
    // still be cancelled (the away flag, not a focus change, carries it).
    const outside = document.createElement('div');
    outside.textContent = 'elsewhere';
    document.body.appendChild(outside);
    try {
      await act(async () => { fireEvent.pointerDown(outside); });
      expect(document.activeElement).toBe(document.body);
      await act(async () => { releaseCancel(); });
      await vi.waitFor(() => {
        const btn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
        expect(btn.textContent).toBe('Cancel download');
        expect(btn.disabled).toBe(false);
      });
      await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
      expect(document.activeElement).toBe(document.body);
      expect(document.activeElement).not.toBe(searchBox);
    } finally {
      outside.remove();
    }
  });

  it('keeps the Cancelling… mark when the backend confirms the download was running (resolve true)', async () => {
    await openApp();
    let releaseCancel!: () => void;
    const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
    useAppStore.setState({
      cancelWorkshopDownload: async () => { await cancelGate; return true; },
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 5, state: 'downloading' } },
    });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    // Focus Cancel FIRST (as a real keyboard/mouse user would): the
    // entry-removal recovery below may only reclaim focus that was
    // actually in the card — without this pin it could pass vacuously.
    const cancelBtn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
    cancelBtn.focus();
    expect(document.activeElement).toBe(cancelBtn);
    await act(async () => { fireEvent.click(cancelBtn); });
    await act(async () => { releaseCancel(); });
    // Found-running (true) must NOT reset locally or claim "not running":
    // the Cancelling… mark stands until the backend's cancelled progress
    // lands and removes the entry, which is simulated here.
    await act(async () => {});
    const still = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
    expect(still.textContent).toBe('Cancelling…');
    expect(still.disabled).toBe(true);
    expect(useFeedback.getState().toasts.some((t) => t.message.includes('not running yet'))).toBe(false);
    // The cancelled progress lands: the entry is removed, the focused
    // Cancel button unmounts with it, and focus must be recovered to the
    // Search box (not dropped on <body>).
    await act(async () => { useAppStore.setState({ downloadsById: {} }); });
    expect(screen.queryByText('Aurora Peaks')).toBeNull();
    await vi.waitFor(() => expect(document.activeElement).toBe(screen.getByRole('textbox', { name: 'Search library' })));
  });

  it('resets the Cancelling… mark and toasts when the cancel call rejects', async () => {
    await openApp();
    useAppStore.setState({
      cancelWorkshopDownload: async () => { throw new Error('backend down'); },
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 5, state: 'downloading' } },
    });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    // Establish focus on Cancel first, as in the not-found path: the reject
    // settle must recover focus to Search the same way.
    const cancelBtn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
    cancelBtn.focus();
    expect(document.activeElement).toBe(cancelBtn);
    await act(async () => { fireEvent.click(cancelBtn); });
    // Simulate the real-browser drop to <body> (jsdom keeps focus on the
    // disabled button and blur() there is a no-op): via an enabled control.
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    searchBox.focus();
    searchBox.blur();
    // Precondition for the recovery assertion below: focus is ACTUALLY on
    // <body> before the rejected cancel settles (not still on the disabled
    // button as jsdom would leave it) — without this, the recovery-to-search
    // assert could pass by focus never having been lost at all.
    expect(document.activeElement).toBe(document.body);
    await vi.waitFor(() => {
      const btn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
      expect(btn.textContent).toBe('Cancel download');
      expect(btn.disabled).toBe(false);
    });
    await vi.waitFor(() => expect(document.activeElement).toBe(screen.getByRole('textbox', { name: 'Search library' })));
    expect(useFeedback.getState().toasts.some((t) => t.tone === 'error' && t.message.includes('Could not cancel the download') && t.message.includes('backend down'))).toBe(true);
    expect(useFeedback.getState().toasts.some((t) => t.message.includes('not running yet'))).toBe(false);
  });

  it('round-46 #96: SYNCHRONOUSLY throwing cancel double — the throw is promise-normalized (mark clears, error toasts, click does not escape)', async () => {
    await openApp();
    useAppStore.setState({
      // NOT async: the throw escapes the call itself, not a rejection.
      cancelWorkshopDownload: (() => { throw new Error('sync cancel boom46'); }) as never,
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 5, state: 'downloading' } },
    });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    const cancelBtn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
    // The click itself must not throw out of the handler.
    await act(async () => { fireEvent.click(cancelBtn); });
    await vi.waitFor(() => {
      const btn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
      expect(btn.textContent).toBe('Cancel download');
      expect(btn.disabled).toBe(false);
    });
    expect(useFeedback.getState().toasts.some((t) => t.tone === 'error' && t.message.includes('Could not cancel the download') && t.message.includes('sync cancel boom46'))).toBe(true);
  });

  it('round-46 #96: SYNCHRONOUSLY throwing retry double — Retrying mark clears, error toasts, failed card survives, click does not escape', async () => {
    await openApp();
    useAppStore.setState({
      downloadWorkshopItem: (() => { throw new Error('sync retry boom46'); }) as never,
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 5, state: 'error', error: 'Disk full' } },
    });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    const retryBtn = within(card).getByRole('button', { name: 'Retry download: Aurora Peaks' }) as HTMLButtonElement;
    await act(async () => { fireEvent.click(retryBtn); });
    await vi.waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error' && t.message.includes('sync retry boom46'))).toBe(true));
    // Mark cleared (button re-enabled, back to 'Retry') and the failed
    // card + its original error survive the sync-throw settle.
    await vi.waitFor(() => {
      const btn = within(card).getByRole('button', { name: 'Retry download: Aurora Peaks' }) as HTMLButtonElement;
      expect(btn.textContent).toBe('Retry');
      expect(btn.disabled).toBe(false);
      expect(btn.getAttribute('aria-busy')).not.toBe('true');
    });
    expect(useAppStore.getState().downloadsById['123']).toMatchObject({ state: 'error', error: 'Disk full' });
  });

  it('round-46 #96: SYNCHRONOUSLY throwing dismiss double — the throw is swallowed by the host guard (click does not escape, card remains because the dismissal itself failed)', async () => {
    await openApp();
    const dismissStub = (() => { throw new Error('sync dismiss boom46'); }) as never;
    useAppStore.setState({
      dismissDownload: dismissStub,
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 5, state: 'error', error: 'Disk full' } },
    });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    const dismissBtn = within(card).getByRole('button', { name: 'Dismiss download: Aurora Peaks' }) as HTMLButtonElement;
    await act(async () => { fireEvent.click(dismissBtn); });
    await act(async () => {});
    // No escape, and the entry honestly remains (the stub threw before
    // dismissing anything): the card + Retry/Dismiss controls stay.
    expect(screen.getByText('Aurora Peaks')).toBeTruthy();
    expect(useAppStore.getState().downloadsById['123']).toMatchObject({ state: 'error', error: 'Disk full' });
    expect(within(card).getByRole('button', { name: 'Retry download: Aurora Peaks' })).toBeTruthy();
  });

  it('round-47 #96: SAME-TICK dismiss-during-retry (App) — Retry click then Dismiss click in one task: dismiss wins (card+entry gone), the late retry REJECTION toasts nothing over the dismissal, retrying mark cleared, no resurrection', async () => {
    await openApp();
    let rejectRetry!: (error: Error) => void;
    const retryGate = new Promise<void>((_resolve, reject) => { rejectRetry = reject; });
    const retryStub = vi.fn(async () => { await retryGate; });
    useAppStore.setState({
      downloadWorkshopItem: retryStub as never,
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 5, state: 'error', error: 'Disk full' } },
    });
    useFeedback.setState({ toasts: [] });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    const retryBtn = within(card).getByRole('button', { name: 'Retry download: Aurora Peaks' });
    const dismissBtn = within(card).getByRole('button', { name: 'Dismiss download: Aurora Peaks' });
    // SAME TICK: both clicks dispatched synchronously in ONE task (raw
    // dispatchEvent, no act flush between) — the dismiss lands while the
    // retry flight is still pending, before the re-render that would
    // disable Dismiss under 'Retrying…'.
    act(() => {
      retryBtn.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, button: 0 }));
      dismissBtn.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, button: 0 }));
    });
    await vi.waitFor(() => expect(retryStub).toHaveBeenCalledTimes(1));
    await act(async () => {});
    // Dismiss handled the flight: entry + card are gone immediately.
    expect(useAppStore.getState().downloadsById['123']).toBeUndefined();
    expect(screen.queryByText('Aurora Peaks')).toBeNull();
    // The pending retry now REJECTS: its settle must stay silent (the
    // dismiss already handled this flight generation — no 'Download
    // failed' toast over the dismissal), clear the retrying mark, and
    // resurrect nothing.
    rejectRetry(new Error('retry exploded47'));
    await act(async () => {});
    await act(async () => {});
    expect(useFeedback.getState().toasts.some((t) => t.message.includes('retry exploded47'))).toBe(false);
    expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(false);
    expect(isDownloadRetrying('123')).toBe(false);
    expect(useAppStore.getState().downloadsById['123']).toBeUndefined();
    expect(screen.queryByText('Aurora Peaks')).toBeNull();
  });

  it('a REJECTED cancel settle does NOT steal focus when the user tabbed away mid-flight', async () => {
    await openApp();
    let rejectCancel!: (error: Error) => void;
    const cancelGate = new Promise<void>((_resolve, reject) => { rejectCancel = reject; });
    useAppStore.setState({
      cancelWorkshopDownload: async () => { await cancelGate; return false; },
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 5, state: 'downloading' } },
    });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    const cancelBtn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
    cancelBtn.focus();
    expect(document.activeElement).toBe(cancelBtn);
    await act(async () => { fireEvent.click(cancelBtn); });
    expect(cancelBtn.disabled).toBe(true);
    // Tab away mid-flight to a real control…
    const allFilter = screen.getByRole('button', { name: 'All' });
    allFilter.focus();
    expect(document.activeElement).toBe(allFilter);
    // …then the cancel REJECTS: its settle resets the mark (button back to
    // an enabled Cancel) but focus recovery may only reclaim focus lost to
    // <body>, never steal from the control the user moved to.
    await act(async () => { rejectCancel(new Error('backend down')); });
    await vi.waitFor(() => {
      const btn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
      expect(btn.textContent).toBe('Cancel download');
      expect(btn.disabled).toBe(false);
    });
    await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    expect(document.activeElement).toBe(allFilter);
  });

  it('a Retry settle does NOT steal focus when the user tabbed away mid-flight', async () => {
    await openApp();
    let releaseRetry!: () => void;
    const retryGate = new Promise<void>((resolve) => { releaseRetry = resolve; });
    useAppStore.setState({
      downloadWorkshopItem: async () => { await retryGate; },
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'error', error: 'No space left' } },
    });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    const retryBtn = within(card).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
    retryBtn.focus();
    expect(document.activeElement).toBe(retryBtn);
    await act(async () => { fireEvent.click(retryBtn); });
    await vi.waitFor(() => expect(within(card).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retrying…'));
    // Tab away mid-retry…
    const allFilter = screen.getByRole('button', { name: 'All' });
    allFilter.focus();
    expect(document.activeElement).toBe(allFilter);
    // …then the retry settles back to an enabled Retry: focus stays where
    // the user put it (recovery reclaims only focus lost to <body>).
    await act(async () => { releaseRetry(); });
    // Wait for the SETTLED "Retry" text (re-enabled), not mere existence:
    // the button exists throughout the flight as "Retrying…", so an
    // existence wait could pass pre-settle and assert nothing.
    await vi.waitFor(() => expect(within(card).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retry'));
    await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    expect(document.activeElement).toBe(allFilter);
  });

  it('a Retry initiated from <body> (focus never in the card) does NOT steal focus on settle', async () => {
    await openApp();
    let releaseRetry!: () => void;
    const retryGate = new Promise<void>((resolve) => { releaseRetry = resolve; });
    useAppStore.setState({
      downloadWorkshopItem: async () => { await retryGate; },
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'error', error: 'No space left' } },
    });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    searchBox.focus();
    searchBox.blur();
    expect(document.activeElement).toBe(document.body);
    const retryBtn = within(card).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
    await act(async () => { fireEvent.click(retryBtn); });
    await vi.waitFor(() => expect(within(card).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retrying…'));
    expect(document.activeElement).toBe(document.body);
    await act(async () => { releaseRetry(); });
    await vi.waitFor(() => expect(within(card).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retry'));
    await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    expect(document.activeElement).toBe(document.body);
    expect(document.activeElement).not.toBe(searchBox);
  });

  it('wheel-away to a NON-FOCUSABLE outside element mid-retry-flight cancels settle recovery (focus stays on <body>)', async () => {
    await openApp();
    let releaseRetry!: () => void;
    const retryGate = new Promise<void>((resolve) => { releaseRetry = resolve; });
    useAppStore.setState({
      downloadWorkshopItem: async () => { await retryGate; },
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'error', error: 'No space left' } },
    });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    const retryBtn = within(card).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
    retryBtn.focus();
    expect(document.activeElement).toBe(retryBtn);
    await act(async () => { fireEvent.click(retryBtn); });
    await vi.waitFor(() => expect(within(card).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retrying…'));
    // Disable-drop to <body> (recovery would otherwise reclaim — control
    // leg proves it), then a WHEEL over a non-focusable outside element:
    // no focus change at all, yet the away must cancel recovery.
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    searchBox.focus();
    searchBox.blur();
    expect(document.activeElement).toBe(document.body);
    const outside = document.createElement('div');
    outside.textContent = 'elsewhere';
    document.body.appendChild(outside);
    try {
      await act(async () => { fireEvent.wheel(outside); });
      expect(document.activeElement).toBe(document.body);
      await act(async () => { releaseRetry(); });
      await vi.waitFor(() => expect(within(card).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retry'));
      await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
      expect(document.activeElement).toBe(document.body);
      expect(document.activeElement).not.toBe(searchBox);
    } finally {
      outside.remove();
    }
  });

  it('concurrent TWO-id flights: the per-id away map cancels only the flight whose card was left (in-card events are not away for their own id)', async () => {
    // downloadAwayByIdRef is keyed by workshop id and each flight captures
    // its OWN card element at initiation: an away event inside card A is
    // IN-card for flight A (no cancel) but OUTSIDE card B (flight B
    // cancelled). A single shared away flag (the pre-map shape) would
    // cancel both or neither. Both directions are pinned: phase 1 wheels
    // inside A, phase 2 (fresh flights) wheels inside B.
    await openApp();
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    const runPhase = async (wheelInside: 'A' | 'B') => {
      const gates = new Map<string, () => void>();
      useAppStore.setState({
        downloadWorkshopItem: async (id: string) => {
          await new Promise<void>((resolve) => { gates.set(id, resolve); });
        },
        downloadsById: {
          '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'error', error: 'No space left' },
          '456': { workshopId: '456', title: 'Broken Peaks', progressPercent: 30, state: 'error', error: 'No space left' },
        },
      });
      const cardA = (await screen.findByText('Aurora Peaks')).closest('article')!;
      const cardB = (await screen.findByText('Broken Peaks')).closest('article')!;
      const retryA = within(cardA).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
      const retryB = within(cardB).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
      // Initiate BOTH flights with focus in their cards (concurrent).
      retryA.focus();
      await act(async () => { fireEvent.click(retryA); });
      await vi.waitFor(() => expect(within(cardA).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retrying…'));
      retryB.focus();
      await act(async () => { fireEvent.click(retryB); });
      await vi.waitFor(() => expect(within(cardB).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retrying…'));
      expect([...gates.keys()].sort()).toEqual(['123', '456']);
      // Wheel INSIDE one card only, then replay the disable-drop to <body>
      // (recovery would otherwise reclaim for BOTH flights).
      await act(async () => { fireEvent.wheel(wheelInside === 'A' ? cardA : cardB); });
      searchBox.focus();
      searchBox.blur();
      expect(document.activeElement).toBe(document.body);
      const [firstId, secondId] = wheelInside === 'A' ? ['456', '123'] : ['123', '456'];
      const [firstCard, secondCard] = wheelInside === 'A' ? [cardB, cardA] : [cardA, cardB];
      // Settle the AWAY flight first: its card re-enables but recovery is
      // cancelled — focus stays on <body>.
      await act(async () => { gates.get(firstId)?.(); });
      await vi.waitFor(() => expect(within(firstCard).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retry'));
      await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
      expect(document.activeElement, `${wheelInside}: away flight ${firstId} must not reclaim`).toBe(document.body);
      // Settle the IN-CARD flight: its away record is clean, so recovery
      // reclaims focus to Search.
      await act(async () => { gates.get(secondId)?.(); });
      await vi.waitFor(() => expect(within(secondCard).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retry'));
      await vi.waitFor(() => expect(document.activeElement).toBe(searchBox));
    };
    await runPhase('A');
    // Phase 2 needs fresh failed cards (phase 1 settled both to Retry —
    // the re-seed inside runPhase restores error state for new flights).
    await runPhase('B');
  });

  it('per-id transition-settle eligibility: a downloadsById CHANGE for A while B is focused mid-retry-flight does not steal; B\'s own settle then recovers', async () => {
    // The transition effect (AllWallpapersView) keys recovery on the
    // SETTLING id: only that id's away record + focus identity count.
    // A settling (downloading→error) while the user's focus identity is
    // B — with B's retry flight still in flight — must NOT reclaim focus
    // to Search (focusedId mismatch + another in-flight, non-settling
    // flight blocks eligibility), even with focus stranded on <body>.
    // When B's OWN flight then settles, its recovery owns the reclaim.
    await openApp();
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    let releaseB!: () => void;
    const gateB = new Promise<void>((resolve) => { releaseB = resolve; });
    useAppStore.setState({
      downloadWorkshopItem: async () => { await gateB; },
      downloadsById: {
        '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'downloading' },
        '456': { workshopId: '456', title: 'Broken Peaks', progressPercent: 30, state: 'error', error: 'No space left' },
      },
    });
    const cardA = (await screen.findByText('Aurora Peaks')).closest('article')!;
    const cardB = (await screen.findByText('Broken Peaks')).closest('article')!;
    const retryB = within(cardB).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
    // Focus identity = B before initiating B's retry flight (the flight
    // captures had-focus; the root focus capture records focusedId=B).
    retryB.focus();
    expect(document.activeElement).toBe(retryB);
    await act(async () => { fireEvent.click(retryB); });
    await vi.waitFor(() => expect(within(cardB).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retrying…'));
    // Replay the disable-drop to <body> WITHOUT a focusin elsewhere
    // (a search-box focus/blur would clear the focused-id record via
    // the root focus capture and mask the eligibility identity): the
    // un-disable → blur → re-disable replay (jsdom will not blur a
    // disabled button) leaves focusedId=B recorded, exactly as a
    // browser disable-drop does.
    await act(async () => {
      retryB.removeAttribute('disabled');
      retryB.blur();
      retryB.setAttribute('disabled', '');
    });
    expect(document.activeElement).toBe(document.body);
    // A's downloadsById TRANSITION lands mid-B-flight (B entry unchanged:
    // error→error, so B is NOT in settlingIds).
    await act(async () => {
      useAppStore.setState({
        downloadsById: {
          '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'error', error: 'Network died' },
          '456': { workshopId: '456', title: 'Broken Peaks', progressPercent: 30, state: 'error', error: 'No space left' },
        },
      });
    });
    // The A transition really landed (its card now offers Retry)…
    expect(within(cardA).getByRole('button', { name: /^Retry download:/ })).toBeTruthy();
    // …but NO steal: focus stays on <body>, never reclaimed to Search by
    // A's settle while B holds the focus identity / in-flight slot.
    await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
    expect(document.activeElement).toBe(document.body);
    expect(document.activeElement).not.toBe(searchBox);
    // B's OWN settle then recovers: the retry flight's finally reclaim
    // (had-focus at initiation, no B away record, focus on <body>)
    // lands on Search.
    await act(async () => { releaseB(); });
    await vi.waitFor(() => expect(within(cardB).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retry'));
    await vi.waitFor(() => expect(document.activeElement).toBe(searchBox));
  });

  it('touchmove/scroll-away mid-retry-flight cancels settle recovery (touchmove and scroll legs)', async () => {
    // Twins of the wheel-away pin: touchmove (touch-scroll) and scroll on
    // a non-focusable outside element end recovery rights exactly like
    // wheel. Each event gets a FRESH focused flight.
    await openApp();
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    for (const kind of ['touchMove', 'scroll'] as const) {
      let releaseRetry!: () => void;
      const retryGate = new Promise<void>((resolve) => { releaseRetry = resolve; });
      useAppStore.setState({
        downloadWorkshopItem: async () => { await retryGate; },
        downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'error', error: 'No space left' } },
      });
      const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
      const retryBtn = within(card).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
      retryBtn.focus();
      expect(document.activeElement, kind).toBe(retryBtn);
      await act(async () => { fireEvent.click(retryBtn); });
      await vi.waitFor(() => expect(within(card).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retrying…'));
      searchBox.focus();
      searchBox.blur();
      expect(document.activeElement, kind).toBe(document.body);
      const outside = document.createElement('div');
      outside.textContent = 'elsewhere';
      document.body.appendChild(outside);
      try {
        await act(async () => { fireEvent[kind](outside); });
        expect(document.activeElement, kind).toBe(document.body);
        await act(async () => { releaseRetry(); });
        await vi.waitFor(() => expect(within(card).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retry'));
        await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
        expect(document.activeElement, kind).toBe(document.body);
        expect(document.activeElement, kind).not.toBe(searchBox);
      } finally {
        outside.remove();
      }
    }
  });

  it('away-flag reset AT INITIATION: a stale away from a PRIOR flight does not block a later focused flight reclaiming focus', async () => {
    // retryDownload resets downloadAwayRef at initiation (AllWallpapersView:
    // `downloadAwayRef.current = false` before the invoke). Flight 1 goes
    // wheel-away mid-flight: its settle recovery is cancelled and the away
    // flag STAYS set afterwards (nothing clears it at settle). Flight 2 —
    // a fresh focused Retry initiation — must reset it, so ITS settle (the
    // disable-drop to <body> replayed, no new away) reclaims focus to
    // Search. Without the initiation reset, flight 1's stale away would
    // block flight 2's recovery forever.
    await openApp();
    const seedFailed = () => useAppStore.setState({
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'error', error: 'No space left' } },
    });
    const getCard = async () => (await screen.findByText('Aurora Peaks')).closest('article')!;
    // Flight 1: focused initiation, wheel-away, settle stays on <body>.
    let release1!: () => void;
    const gate1 = new Promise<void>((resolve) => { release1 = resolve; });
    useAppStore.setState({ downloadWorkshopItem: async () => { await gate1; } });
    seedFailed();
    const card1 = await getCard();
    const retry1 = within(card1).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
    retry1.focus();
    expect(document.activeElement).toBe(retry1);
    await act(async () => { fireEvent.click(retry1); });
    await vi.waitFor(() => expect(within(card1).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retrying…'));
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    searchBox.focus();
    searchBox.blur();
    expect(document.activeElement).toBe(document.body);
    const outside = document.createElement('div');
    outside.textContent = 'elsewhere';
    document.body.appendChild(outside);
    try {
      await act(async () => { fireEvent.wheel(outside); });
      await act(async () => { release1(); });
      await vi.waitFor(() => expect(within(card1).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retry'));
      await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
      // Flight 1's away cancelled its recovery (focus stranded on <body>)…
      expect(document.activeElement).toBe(document.body);
    } finally {
      outside.remove();
    }
    // Flight 2: focused initiation again. The stale away flag from flight 1
    // is still set at this point — initiation must clear it.
    let release2!: () => void;
    const gate2 = new Promise<void>((resolve) => { release2 = resolve; });
    useAppStore.setState({ downloadWorkshopItem: async () => { await gate2; } });
    seedFailed();
    const card2 = await getCard();
    const retry2 = within(card2).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
    retry2.focus();
    expect(document.activeElement).toBe(retry2);
    await act(async () => { fireEvent.click(retry2); });
    await vi.waitFor(() => expect(within(card2).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retrying…'));
    // Disable-drop to <body> only (NO wheel/pointer/keyboard away this flight).
    searchBox.focus();
    searchBox.blur();
    expect(document.activeElement).toBe(document.body);
    await act(async () => { release2(); });
    await vi.waitFor(() => expect(within(card2).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retry'));
    // …so flight 2's settle reclaims focus to Search (a stale away flag
    // surviving initiation would leave it stranded on <body>).
    await vi.waitFor(() => expect(document.activeElement).toBe(searchBox));
  });

  it('away-reset AT INITIATION, mechanism-isolating (retry): flight 2 dispatched by click WITHOUT focusing card A — only beginDownloadFlight can clear A stale away', async () => {
    // The focused-flight leg above cannot isolate the initiation reset
    // (beginDownloadFlight's `delete`): focusing Retry A fires focusin,
    // and BOTH focus handlers delete A's away record themselves (root
    // onFocusCapture + document focusin), masking a deleted initiation
    // reset. Here flight 2 is initiated by a click dispatched on card
    // A's Retry WITHOUT focusing A (activeElement stays on card B's
    // Retry, focused first — that focusin deletes only B away and sets
    // the had-focus identity the initiation captures). A's stale away
    // from flight 1 therefore survives every focus handler; only
    // beginDownloadFlight at initiation can clear it. Deleting that
    // reset strands flight 2's settle on <body>.
    await openApp();
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    const seedBoth = () => useAppStore.setState({
      downloadsById: {
        '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'error', error: 'No space left' },
        '456': { workshopId: '456', title: 'Broken Peaks', progressPercent: 30, state: 'error', error: 'No space left' },
      },
    });
    const getCard = async (title: string) => (await screen.findByText(title)).closest('article')!;
    // Flight 1 (card A): focused initiation, wheel-away, settle blocked.
    let release1!: () => void;
    const gate1 = new Promise<void>((resolve) => { release1 = resolve; });
    useAppStore.setState({ downloadWorkshopItem: async () => { await gate1; } });
    seedBoth();
    const cardA1 = await getCard('Aurora Peaks');
    const retryA1 = within(cardA1).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
    retryA1.focus();
    expect(document.activeElement).toBe(retryA1);
    await act(async () => { fireEvent.click(retryA1); });
    await vi.waitFor(() => expect(within(cardA1).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retrying…'));
    searchBox.focus();
    searchBox.blur();
    expect(document.activeElement).toBe(document.body);
    const outside = document.createElement('div');
    outside.textContent = 'elsewhere';
    document.body.appendChild(outside);
    try {
      await act(async () => { fireEvent.wheel(outside); });
      await act(async () => { release1(); });
      await vi.waitFor(() => expect(within(cardA1).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retry'));
      await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
      // Flight 1 away cancelled its recovery: A away record is now stale-set.
      expect(document.activeElement).toBe(document.body);
    } finally {
      outside.remove();
    }
    // Flight 2 (card A again): focus card B (had-focus identity for the
    // initiation capture; deletes only B away), then DISPATCH the click
    // on A's Retry without ever focusing A (no A focusin).
    let release2!: () => void;
    const gate2 = new Promise<void>((resolve) => { release2 = resolve; });
    useAppStore.setState({ downloadWorkshopItem: async () => { await gate2; } });
    seedBoth();
    const cardA2 = await getCard('Aurora Peaks');
    const cardB2 = await getCard('Broken Peaks');
    const retryA2 = within(cardA2).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
    const retryB2 = within(cardB2).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
    retryB2.focus();
    expect(document.activeElement).toBe(retryB2);
    await act(async () => { fireEvent.click(retryA2); });
    // Initiation ran with focus on B, never on A.
    expect(document.activeElement).toBe(retryB2);
    await vi.waitFor(() => expect(within(cardA2).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retrying…'));
    // Stranded-focus replay (blur only — no focusin anywhere): settle
    // recovery may reclaim only if A's stale away was reset at initiation.
    await act(async () => { retryB2.blur(); });
    expect(document.activeElement).toBe(document.body);
    await act(async () => { release2(); });
    await vi.waitFor(() => expect(within(cardA2).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retry'));
    await vi.waitFor(() => expect(document.activeElement).toBe(searchBox));
  });

  it('CANCEL twin: away-flag reset AT INITIATION — a stale away from a prior cancel flight does not block a later focused flight reclaiming focus', async () => {
    // Twin of the retry two-flight pin above for the CANCEL initiation path
    // (AllWallpapersView cancelDownload resets downloadAwayRef at line 342,
    // retryDownload at 364): flight 1 pointer-aways mid-cancel-flight and
    // its settle recovery is cancelled (away flag stays set); flight 2's
    // focused initiation must clear it so ITS settle reclaims to Search.
    await openApp();
    const seedDownloading = () => useAppStore.setState({
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 5, state: 'downloading' } },
    });
    const getCard = async () => (await screen.findByText('Aurora Peaks')).closest('article')!;
    const settledCancel = async (card: HTMLElement) => {
      await vi.waitFor(() => {
        const btn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
        expect(btn.textContent).toBe('Cancel download');
        expect(btn.disabled).toBe(false);
      });
    };
    // Flight 1: focused initiation, pointer-away outside, settle stays lost.
    let release1!: () => void;
    const gate1 = new Promise<void>((resolve) => { release1 = resolve; });
    useAppStore.setState({ cancelWorkshopDownload: async () => { await gate1; return false; } });
    seedDownloading();
    const card1 = await getCard();
    const cancel1 = within(card1).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
    cancel1.focus();
    expect(document.activeElement).toBe(cancel1);
    await act(async () => { fireEvent.click(cancel1); });
    await vi.waitFor(() => expect(within(card1).getByRole('button', { name: 'Cancel download: Aurora Peaks' }).textContent).toBe('Cancelling…'));
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    searchBox.focus();
    searchBox.blur();
    expect(document.activeElement).toBe(document.body);
    const outside = document.createElement('div');
    outside.textContent = 'elsewhere';
    document.body.appendChild(outside);
    try {
      await act(async () => { fireEvent.pointerDown(outside); });
      await act(async () => { release1(); });
      await settledCancel(card1);
      await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
      expect(document.activeElement).toBe(document.body);
    } finally {
      outside.remove();
    }
    // Flight 2: focused initiation again — initiation must reset the stale
    // away, so this settle (disable-drop only, no new away) reclaims Search.
    let release2!: () => void;
    const gate2 = new Promise<void>((resolve) => { release2 = resolve; });
    useAppStore.setState({ cancelWorkshopDownload: async () => { await gate2; return false; } });
    seedDownloading();
    const card2 = await getCard();
    const cancel2 = within(card2).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
    cancel2.focus();
    expect(document.activeElement).toBe(cancel2);
    await act(async () => { fireEvent.click(cancel2); });
    await vi.waitFor(() => expect(within(card2).getByRole('button', { name: 'Cancel download: Aurora Peaks' }).textContent).toBe('Cancelling…'));
    searchBox.focus();
    searchBox.blur();
    expect(document.activeElement).toBe(document.body);
    await act(async () => { release2(); });
    await settledCancel(card2);
    await vi.waitFor(() => expect(document.activeElement).toBe(searchBox));
  });

  it('away-reset AT INITIATION, mechanism-isolating (cancel): flight 2 dispatched by click WITHOUT focusing card A — only beginDownloadFlight can clear A stale away', async () => {
    // Cancel twin of the retry isolation leg above: flight 2's cancel
    // is dispatched by click on card A's Cancel while focus sits on
    // card B's Cancel (whose focusin deletes only B away and supplies
    // the had-focus identity captured at initiation). No A focusin
    // ever fires, so A's stale away from flight 1 can be cleared only
    // by beginDownloadFlight's initiation reset.
    await openApp();
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    const seedBoth = () => useAppStore.setState({
      downloadsById: {
        '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 5, state: 'downloading' },
        '456': { workshopId: '456', title: 'Broken Peaks', progressPercent: 5, state: 'downloading' },
      },
    });
    const getCard = async (title: string) => (await screen.findByText(title)).closest('article')!;
    const settledCancel = async (card: HTMLElement) => {
      await vi.waitFor(() => {
        const btn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
        expect(btn.textContent).toBe('Cancel download');
        expect(btn.disabled).toBe(false);
      });
    };
    // Flight 1 (card A): focused initiation, pointer-away, settle blocked.
    let release1!: () => void;
    const gate1 = new Promise<void>((resolve) => { release1 = resolve; });
    useAppStore.setState({ cancelWorkshopDownload: async () => { await gate1; return false; } });
    seedBoth();
    const cardA1 = await getCard('Aurora Peaks');
    const cancelA1 = within(cardA1).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
    cancelA1.focus();
    expect(document.activeElement).toBe(cancelA1);
    await act(async () => { fireEvent.click(cancelA1); });
    await vi.waitFor(() => expect(within(cardA1).getByRole('button', { name: 'Cancel download: Aurora Peaks' }).textContent).toBe('Cancelling…'));
    searchBox.focus();
    searchBox.blur();
    expect(document.activeElement).toBe(document.body);
    const outside = document.createElement('div');
    outside.textContent = 'elsewhere';
    document.body.appendChild(outside);
    try {
      await act(async () => { fireEvent.pointerDown(outside); });
      await act(async () => { release1(); });
      await settledCancel(cardA1);
      await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
      expect(document.activeElement).toBe(document.body);
    } finally {
      outside.remove();
    }
    // Flight 2 (card A again): focus card B, dispatch A cancel click
    // without focusing A.
    let release2!: () => void;
    const gate2 = new Promise<void>((resolve) => { release2 = resolve; });
    useAppStore.setState({ cancelWorkshopDownload: async () => { await gate2; return false; } });
    seedBoth();
    const cardA2 = await getCard('Aurora Peaks');
    const cardB2 = await getCard('Broken Peaks');
    const cancelA2 = within(cardA2).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
    const cancelB2 = within(cardB2).getByRole('button', { name: 'Cancel download: Broken Peaks' }) as HTMLButtonElement;
    cancelB2.focus();
    expect(document.activeElement).toBe(cancelB2);
    await act(async () => { fireEvent.click(cancelA2); });
    expect(document.activeElement).toBe(cancelB2);
    await vi.waitFor(() => expect(within(cardA2).getByRole('button', { name: 'Cancel download: Aurora Peaks' }).textContent).toBe('Cancelling…'));
    await act(async () => { cancelB2.blur(); });
    expect(document.activeElement).toBe(document.body);
    await act(async () => { release2(); });
    await settledCancel(cardA2);
    await vi.waitFor(() => expect(document.activeElement).toBe(searchBox));
  });

  it('keyboard scroll-away (Arrow/Page/Home/End/Space on <body>) mid-retry-flight cancels settle recovery for every key', async () => {
    await openApp();
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    // Each key gets a FRESH retry flight (focus Retry -> click -> Retrying…
    // -> disable-drop to <body> -> keydown on body -> settle): the handler
    // treats every scroll key alike, but each key is proven, not sampled.
    for (const key of ['ArrowDown', 'ArrowUp', 'ArrowLeft', 'ArrowRight', 'PageDown', 'PageUp', 'Home', 'End', ' ', 'Spacebar']) {
      let releaseRetry!: () => void;
      const retryGate = new Promise<void>((resolve) => { releaseRetry = resolve; });
      useAppStore.setState({
        downloadWorkshopItem: async () => { await retryGate; },
        downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'error', error: 'No space left' } },
      });
      const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
      const retryBtn = within(card).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
      retryBtn.focus();
      expect(document.activeElement, key).toBe(retryBtn);
      await act(async () => { fireEvent.click(retryBtn); });
      await vi.waitFor(() => expect(within(card).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retrying…'));
      // Disable-drop to <body> (recovery WOULD reclaim to Search if the
      // scroll-away did not cancel it — the focused-retry control legs
      // prove that), then the scroll key lands on <body> itself.
      searchBox.focus();
      searchBox.blur();
      expect(document.activeElement, key).toBe(document.body);
      await act(async () => { fireEvent.keyDown(document.body, { key }); });
      expect(document.activeElement, key).toBe(document.body);
      await act(async () => { releaseRetry(); });
      await vi.waitFor(() => expect(within(card).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retry'));
      await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
      expect(document.activeElement, key).toBe(document.body);
      expect(document.activeElement, key).not.toBe(searchBox);
    }
  });

  it('a REJECTED pre-progress Retry settle clears Retrying and recovers focus (not stuck retrying)', async () => {
    await openApp();
    let rejectRetry!: (error: Error) => void;
    const retryGate = new Promise<void>((_resolve, reject) => { rejectRetry = reject; });
    useAppStore.setState({
      // Rejects before ANY progress event: the card must not stay in the
      // Retrying… busy state (a finally-less settle would strand it), and
      // focus recovery must still run.
      downloadWorkshopItem: async () => { await retryGate; },
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'error', error: 'No space left' } },
    });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    const retryBtn = within(card).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
    retryBtn.focus();
    expect(document.activeElement).toBe(retryBtn);
    await act(async () => { fireEvent.click(retryBtn); });
    // Simulate the disable-drop to <body> (as in the double-click pin).
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    searchBox.focus();
    searchBox.blur();
    expect(document.activeElement).toBe(document.body);
    await vi.waitFor(() => expect(within(card).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retrying…'));
    await act(async () => { rejectRetry(new Error('network down before progress')); });
    // Retrying cleared on REJECT settle: an enabled Retry button is back.
    await vi.waitFor(() => {
      const btn = within(card).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
      expect(btn.disabled).toBe(false);
    });
    expect(within(card).queryByText('Retrying…')).toBeNull();
    // Focus lost to <body> during the flight is recovered to Search — the
    // rejection path must run the same focus recovery as a resolve.
    await vi.waitFor(() => expect(document.activeElement).toBe(searchBox));
  });

  it('rejected-retry toast gate, BOTH sides: a generic rejection toasts "Download failed", a cancel-message rejection stays silent', async () => {
    // retryDownload's catch: `if (!isCancelMessage(e)) toast.error(e,
    // 'Download failed')` — generic errors surface, user-cancels
    // (/^download cancelled/i) never toast. Each side gets a fresh flight.
    await openApp();
    const runRejectedRetry = async (error: Error) => {
      useFeedback.setState({ toasts: [] });
      let rejectRetry!: (error: Error) => void;
      const retryGate = new Promise<void>((_resolve, reject) => { rejectRetry = reject; });
      useAppStore.setState({
        downloadWorkshopItem: async () => { await retryGate; },
        downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'error', error: 'No space left' } },
      });
      const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
      const retryBtn = within(card).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
      await act(async () => { fireEvent.click(retryBtn); });
      await vi.waitFor(() => expect(within(card).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retrying…'));
      await act(async () => { rejectRetry(error); });
      await vi.waitFor(() => {
        const btn = within(card).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
        expect(btn.disabled).toBe(false);
      });
    };
    // Generic side: the toast fires with the Download failed prefix.
    await runRejectedRetry(new Error('network down before progress'));
    expect(useFeedback.getState().toasts).toEqual([
      expect.objectContaining({ tone: 'error', message: expect.stringContaining('Download failed') }),
    ]);
    expect(useFeedback.getState().toasts[0].message).toContain('network down before progress');
    // Cancel side: silent — no toast at all (the user stopped it).
    await runRejectedRetry(new Error('Download cancelled by user'));
    expect(useFeedback.getState().toasts).toEqual([]);
  });

  it('guards a double-clicked Retry on a failed Library card', async () => {
    await openApp();
    let releaseRetry!: () => void;
    const retryGate = new Promise<void>((resolve) => { releaseRetry = resolve; });
    const attempts: string[] = [];
    useAppStore.setState({
      downloadWorkshopItem: async (id: string) => { attempts.push(id); await retryGate; },
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 30, state: 'error', error: 'No space left' } },
    });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    // Establish focus on Retry first: the retrying state disables it (focus
    // drops to <body>), and the retry SETTLE must recover focus to Search.
    const retryBtn = within(card).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
    retryBtn.focus();
    expect(document.activeElement).toBe(retryBtn);
    await act(async () => { fireEvent.click(retryBtn); });
    // Simulate the real-browser drop to <body> when Retry disables (jsdom
    // keeps focus on the disabled button): via an enabled control.
    const searchBox = screen.getByRole('textbox', { name: 'Search library' });
    searchBox.focus();
    searchBox.blur();
    // Precondition asserted BEFORE the retry settles: focus is actually on
    // <body> (the disabled Retry dropped it, simulated above) — without
    // this, the post-settle recovery-to-Search assertion below could pass
    // by focus never having been lost at all.
    expect(document.activeElement).toBe(document.body);
    // While the retry runs the button shows Retrying… and ignores more clicks.
    await vi.waitFor(() => expect(within(card).getByRole('button', { name: /^Retry download:/ }).textContent).toBe('Retrying…'));
    fireEvent.click(within(card).getByRole('button', { name: /^Retry download:/ }));
    expect(attempts).toEqual(['123']);
    await act(async () => { releaseRetry(); });
    // Settled wait (round-20 #95): the button EXISTS throughout (Retrying…),
    // so existence alone passes before settle — require the settled text
    // 'Retry' AND re-enabled, proving the flight actually finished disabled→
    // enabled rather than the wait returning on the always-present button.
    await vi.waitFor(() => {
      const btn = within(card).getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
      expect(btn.textContent).toBe('Retry');
      expect(btn.disabled).toBe(false);
    });
    expect(attempts).toEqual(['123']);
    await vi.waitFor(() => expect(document.activeElement).toBe(screen.getByRole('textbox', { name: 'Search library' })));
  });

  it('round-49 #96: guards a double-clicked CANCEL on a downloading Library card — second click while Cancelling… does not re-invoke the cancel (exactly one call, one not-running toast, mark clears on settle)', async () => {
    await openApp();
    let releaseCancel!: () => void;
    const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
    const cancelStub = vi.fn(async () => { await cancelGate; return false; });
    useAppStore.setState({
      cancelWorkshopDownload: cancelStub as never,
      downloadsById: { '123': { workshopId: '123', title: 'Aurora Peaks', progressPercent: 5, state: 'downloading' } },
    });
    useFeedback.setState({ toasts: [] });
    const card = (await screen.findByText('Aurora Peaks')).closest('article')!;
    const cancelBtn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
    cancelBtn.focus();
    expect(document.activeElement).toBe(cancelBtn);
    await act(async () => { fireEvent.click(cancelBtn); });
    expect(cancelStub).toHaveBeenCalledTimes(1);
    // While Cancelling…: further clicks (including a raw double-click
    // dispatch on the now-disabled button) must not re-invoke.
    await vi.waitFor(() => expect(within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }).textContent).toBe('Cancelling…'));
    await act(async () => { fireEvent.click(within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' })); });
    await act(async () => { fireEvent.click(within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' })); });
    expect(cancelStub).toHaveBeenCalledTimes(1);
    await act(async () => { releaseCancel(); });
    await vi.waitFor(() => {
      const btn = within(card).getByRole('button', { name: 'Cancel download: Aurora Peaks' }) as HTMLButtonElement;
      expect(btn.textContent).toBe('Cancel download');
      expect(btn.disabled).toBe(false);
    });
    expect(cancelStub).toHaveBeenCalledTimes(1);
    expect(cancelStub).toHaveBeenCalledWith('123');
    // Exactly ONE not-running toast from the single settle.
    const notRunning = useFeedback.getState().toasts.filter((t) => t.message.includes('not running yet'));
    expect(notRunning).toHaveLength(1);
  });

describe('DownloadCard', () => {
  it('cancels once and shows Cancelling…', () => {
    const onCancel = vi.fn();
    const { rerender } = render(<DownloadCard workshopId="9" title="T" preview={null} percent={10}
      onCancel={onCancel} onRetry={vi.fn()} onDismiss={vi.fn()} />);
    fireEvent.click(screen.getByRole('button', { name: 'Cancel download: T' }));
    expect(onCancel).toHaveBeenCalledWith('9');
    rerender(<DownloadCard workshopId="9" title="T" preview={null} percent={10} cancelling
      onCancel={onCancel} onRetry={vi.fn()} onDismiss={vi.fn()} />);
    const button = screen.getByRole('button', { name: 'Cancel download: T' }) as HTMLButtonElement;
    expect(button.disabled).toBe(true);
    expect(button.textContent).toBe('Cancelling…');
  });

  it('renders the retrying state inert', () => {
    const onRetry = vi.fn();
    const onDismiss = vi.fn();
    render(<DownloadCard workshopId="9" title="T" preview={null} percent={10} failed error="Boom" retrying
      onCancel={vi.fn()} onRetry={onRetry} onDismiss={onDismiss} />);
    const button = screen.getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
    expect(button.disabled).toBe(true);
    expect(button.getAttribute('aria-busy')).toBe('true');
    // The accessible name stays "Retry download: T"; the Retrying… state
    // is the button TEXT (and disabled/aria-busy), not a renamed button.
    expect(button.textContent).toBe('Retrying…');
    // Dismiss is inert too while retrying: a mid-retry dismiss must not drop
    // the card out from under the running retry.
    const dismiss = screen.getByRole('button', { name: /^Dismiss download:/ }) as HTMLButtonElement;
    expect(dismiss.disabled).toBe(true);
    // Dismiss is inert while retrying but does not announce busy itself —
    // the busy state belongs only on the Retry button running the operation.
    expect(dismiss.getAttribute('aria-busy')).toBeNull();
  });

  it('calls onRetry and onDismiss from a failed card', () => {
    const onRetry = vi.fn();
    const onDismiss = vi.fn();
    render(<DownloadCard workshopId="9" title="T" preview={null} percent={10} failed error="Boom"
      onCancel={vi.fn()} onRetry={onRetry} onDismiss={onDismiss} />);
    fireEvent.click(screen.getByRole('button', { name: /^Retry download:/ }));
    expect(onRetry).toHaveBeenCalledTimes(1);
    expect(onRetry).toHaveBeenCalledWith('9');
    fireEvent.click(screen.getByRole('button', { name: /^Dismiss download:/ }));
    expect(onDismiss).toHaveBeenCalledTimes(1);
    expect(onDismiss).toHaveBeenCalledWith('9');
    expect(screen.queryByRole('button', { name: 'Cancel download: T' })).toBeNull();
  });

  it('round-42 #96: percent clamp — over-100 and negative percents clamp the bar value and label', () => {
    const { rerender } = render(<DownloadCard workshopId="9" title="ClampTitle" preview={null} percent={150}
      onCancel={vi.fn()} onRetry={vi.fn()} onDismiss={vi.fn()} />);
    let bar = screen.getByRole('progressbar', { name: 'Downloading ClampTitle' });
    expect(bar.getAttribute('aria-valuenow')).toBe('100');
    expect(screen.getByText('Downloading 100%')).toBeTruthy();
    rerender(<DownloadCard workshopId="9" title="ClampTitle" preview={null} percent={-20}
      onCancel={vi.fn()} onRetry={vi.fn()} onDismiss={vi.fn()} />);
    bar = screen.getByRole('progressbar', { name: 'Downloading ClampTitle' });
    expect(bar.getAttribute('aria-valuenow')).toBe('0');
    expect(screen.getByText('Downloading 0%')).toBeTruthy();
    // Rounding rides the clamp: 42.6 → 43 (the existing App-level pin).
    rerender(<DownloadCard workshopId="9" title="ClampTitle" preview={null} percent={42.6}
      onCancel={vi.fn()} onRetry={vi.fn()} onDismiss={vi.fn()} />);
    expect(screen.getByRole('progressbar', { name: 'Downloading ClampTitle' }).getAttribute('aria-valuenow')).toBe('43');
  });

  it('round-45 #96: NaN/Infinity percents — non-finite values render 0 (never NaN%/100%): label, aria-valuenow and bar width all read 0', () => {
    const { rerender } = render(<DownloadCard workshopId="9" title="NanTitle" preview={null} percent={Number.NaN}
      onCancel={vi.fn()} onRetry={vi.fn()} onDismiss={vi.fn()} />);
    for (const percent of [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY]) {
      rerender(<DownloadCard workshopId="9" title="NanTitle" preview={null} percent={percent}
        onCancel={vi.fn()} onRetry={vi.fn()} onDismiss={vi.fn()} />);
      const bar = screen.getByRole('progressbar', { name: 'Downloading NanTitle' });
      // isFinite gate: +Infinity is 0, NOT clamped-to-100 (a clamp-only
      // mutant reads Math.min(100, Infinity) === 100 here).
      expect(bar.getAttribute('aria-valuenow'), String(percent)).toBe('0');
      expect(screen.getByText('Downloading 0%'), String(percent)).toBeTruthy();
      expect(screen.getByRole('img', { name: 'NanTitle, downloading 0%' }), String(percent)).toBeTruthy();
      const fill = bar.firstElementChild as HTMLElement;
      expect(fill.style.width, String(percent)).toBe('0%');
    }
    // Finite control still rounds/clamps (the gate does not zero finite):
    rerender(<DownloadCard workshopId="9" title="NanTitle" preview={null} percent={55.4}
      onCancel={vi.fn()} onRetry={vi.fn()} onDismiss={vi.fn()} />);
    expect(screen.getByRole('progressbar', { name: 'Downloading NanTitle' }).getAttribute('aria-valuenow')).toBe('55');
  });

  it('round-42 #96: aria-busy — downloading card is busy, failed card is not (retry button carries its own retrying busy)', () => {
    const { rerender } = render(<DownloadCard workshopId="9" title="BusyTitle" preview={null} percent={10}
      onCancel={vi.fn()} onRetry={vi.fn()} onDismiss={vi.fn()} />);
    const article = screen.getByRole('progressbar', { name: 'Downloading BusyTitle' }).closest('article')!;
    expect(article.getAttribute('aria-busy')).toBe('true');
    rerender(<DownloadCard workshopId="9" title="BusyTitle" preview={null} percent={10} failed error="Boom"
      onCancel={vi.fn()} onRetry={vi.fn()} onDismiss={vi.fn()} />);
    const failedArticle = screen.getByRole('button', { name: /^Retry download:/ }).closest('article')!;
    expect(failedArticle.getAttribute('aria-busy')).toBe('false');
  });

  it('round-42 #96: empty-error failed card — null/empty error falls back to the generic "Download failed" meta + label', () => {
    const { rerender } = render(<DownloadCard workshopId="9" title="EmptyErr" preview={null} percent={0} failed error={null}
      onCancel={vi.fn()} onRetry={vi.fn()} onDismiss={vi.fn()} />);
    // Both the progress label and the meta line fall back to the generic
    // text when the error is empty (error || 'Download failed').
    expect(screen.getAllByText('Download failed')).toHaveLength(2);
    expect(screen.getByRole('img', { name: 'EmptyErr, download failed' })).toBeTruthy();
    rerender(<DownloadCard workshopId="9" title="EmptyErr" preview={null} percent={0} failed error=""
      onCancel={vi.fn()} onRetry={vi.fn()} onDismiss={vi.fn()} />);
    expect(screen.getAllByText('Download failed')).toHaveLength(2);
    // A real error still wins over the fallback (control): meta shows it,
    // the label keeps the generic failed text.
    rerender(<DownloadCard workshopId="9" title="EmptyErr" preview={null} percent={0} failed error="Disk full42"
      onCancel={vi.fn()} onRetry={vi.fn()} onDismiss={vi.fn()} />);
    expect(screen.getByText('Disk full42')).toBeTruthy();
    expect(screen.getAllByText('Download failed')).toHaveLength(1);
  });

  it('round-43 #96: onCardUnmount — identity change while mounted does NOT fire cleanup; real unmount fires the LATEST callback once with the CURRENT workshopId', () => {
    const firstUnmount = vi.fn();
    const secondUnmount = vi.fn();
    const view = render(<DownloadCard workshopId="111" title="UnmountTitle" preview={null} percent={10}
      onCancel={vi.fn()} onRetry={vi.fn()} onDismiss={vi.fn()} onCardUnmount={firstUnmount} />);
    // Identity change (new callback + new workshopId) while mounted:
    // the empty-deps cleanup must NOT run spuriously.
    view.rerender(<DownloadCard workshopId="222" title="UnmountTitle" preview={null} percent={20}
      onCancel={vi.fn()} onRetry={vi.fn()} onDismiss={vi.fn()} onCardUnmount={secondUnmount} />);
    expect(firstUnmount).not.toHaveBeenCalled();
    expect(secondUnmount).not.toHaveBeenCalled();
    // Real unmount: the LATEST callback fires exactly once, with the
    // CURRENT workshopId (refs, not the mount-time captures).
    view.unmount();
    expect(secondUnmount).toHaveBeenCalledTimes(1);
    expect(secondUnmount).toHaveBeenCalledWith('222');
    expect(firstUnmount).not.toHaveBeenCalled();
  });

  it('round-43 #96: callback-identity — rerenders with fresh onRetry/onCancel identities keep the mounted card (retry still fires the latest callback)', async () => {
    const firstRetry = vi.fn();
    const secondRetry = vi.fn();
    const view = render(<DownloadCard workshopId="333" title="IdentTitle" preview={null} percent={0} failed error="Boom"
      onCancel={vi.fn()} onRetry={firstRetry} onDismiss={vi.fn()} />);
    view.rerender(<DownloadCard workshopId="333" title="IdentTitle" preview={null} percent={0} failed error="Boom"
      onCancel={vi.fn()} onRetry={secondRetry} onDismiss={vi.fn()} />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Retry download:/ })); });
    expect(secondRetry).toHaveBeenCalledTimes(1);
    expect(secondRetry).toHaveBeenCalledWith('333');
    expect(firstRetry).not.toHaveBeenCalled();
    view.unmount();
  });

  it('round-48 #96: CANCEL-during-retry SHARED flight — cancel begun while the retry flight is pending shares that flight (no fresh flight, retrying mark survives the cancel settle, retry settle ends the flight; a later Retry runs clean)', async () => {
    await openApp();
    const ID = '654321';
    let rejectRetry!: (error: Error) => void;
    const retryGate = new Promise<void>((_resolve, reject) => { rejectRetry = reject; });
    let retryMode: 'gated' | 'ok' = 'gated';
    const retryStub = vi.fn(async () => { if (retryMode === 'gated') await retryGate; });
    const cancelStub = vi.fn(async () => true);
    useAppStore.setState({
      downloadWorkshopItem: retryStub as never,
      cancelWorkshopDownload: cancelStub as never,
      downloadsById: { [ID]: { workshopId: ID, title: 'Shared Peaks', progressPercent: 30, state: 'error', error: 'Disk full' } },
    });
    useFeedback.setState({ toasts: [] });
    const card = (await screen.findByText('Shared Peaks')).closest('article')!;
    // Retry begins; its flight stays pending behind the gate.
    await act(async () => { fireEvent.click(within(card).getByRole('button', { name: 'Retry download: Shared Peaks' })); });
    expect(retryStub).toHaveBeenCalledTimes(1);
    expect(isDownloadRetrying(ID)).toBe(true);
    // Progress arrives: the card swaps to downloading (Cancel offered)
    // while the retry promise is STILL pending.
    await act(async () => {
      useAppStore.setState((s) => ({
        downloadsById: { ...s.downloadsById, [ID]: { ...s.downloadsById[ID], state: 'downloading', error: undefined } },
      }));
    });
    const cancelBtn = within(card).getByRole('button', { name: 'Cancel download: Shared Peaks' }) as HTMLButtonElement;
    await act(async () => { fireEvent.click(cancelBtn); });
    await act(async () => {});
    expect(cancelStub).toHaveBeenCalledTimes(1);
    expect(cancelStub).toHaveBeenCalledWith(ID);
    // Shared flight: the cancel settle (found-running) must NOT end
    // the retry-owned flight or clear its Retrying mark — the mark
    // survives until the retry itself settles. Its own Cancelling…
    // mark DOES clear (shared-flight branch), so Cancel is live again.
    expect(isDownloadRetrying(ID)).toBe(true);
    const cancelAgain = within(card).getByRole('button', { name: 'Cancel download: Shared Peaks' }) as HTMLButtonElement;
    expect(cancelAgain.textContent).not.toContain('Cancelling…');
    // The retry now rejects: its settle clears Retrying, ends the
    // shared flight, and surfaces the failure (no dismiss handled it).
    rejectRetry(new Error('retry exploded48'));
    await act(async () => {});
    await act(async () => {});
    expect(isDownloadRetrying(ID)).toBe(false);
    expect(useFeedback.getState().toasts.some((t) => t.tone === 'error' && t.message.includes('retry exploded48'))).toBe(true);
    // Flight truly ended (not stranded in-flight): re-seed the failed
    // card and Retry again — a fresh flight runs to completion.
    retryMode = 'ok';
    await act(async () => {
      useAppStore.setState({ downloadsById: { [ID]: { workshopId: ID, title: 'Shared Peaks', progressPercent: 30, state: 'error', error: 'Disk full' } } });
    });
    await act(async () => { fireEvent.click(within(card).getByRole('button', { name: 'Retry download: Shared Peaks' })); });
    await act(async () => {});
    expect(retryStub).toHaveBeenCalledTimes(2);
    expect(isDownloadRetrying(ID)).toBe(false);
  });
});

describe('download previews', () => {
  it('keeps the preview image of the item opened in the preview dialog', async () => {
    await openApp();
    // Open the Workshop preview dialog from the UI and start the download
    // from its button (not via store calls directly).
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Workshop' })); });
    await screen.findByRole('searchbox', { name: 'Search Steam Workshop' }, { timeout: 10000 });
    await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Preview Quiet mountain lake' }, { timeout: 10000 })); });
    const dialog = await screen.findByRole('dialog', { name: 'Workshop Preview' });
    const previewUrl = useAppStore.getState().inspectedWorkshop?.previewUrl;
    expect(previewUrl).toBeTruthy();
    await act(async () => { fireEvent.click(within(dialog).getByRole('button', { name: 'Download with Steam' })); });
    // The browser-preview mock emits progress events for the download, and
    // the download entry carries the dialog item's preview image.
    await vi.waitFor(() => expect(useAppStore.getState().downloadsById['3800000001']?.previewUrl).toBe(previewUrl));
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Library' })); });
    const bar = await screen.findByRole('progressbar', { name: /^Downloading / });
    const img = bar.closest('article')!.querySelector('img');
    expect(img).toBeTruthy();
    expect(img!.getAttribute('src')).toBe(previewUrl);
  }, 15000);

  it('round-50 #96: Library DISMISS-during-cancel TWIN — cancel pending, error flip swaps the card, Dismiss removes the entry while the flight survives; the late settle is silent (no not-running toast, no focus steal) yet ENDS the flight, so a fresh cancel after a new download runs', async () => {
    await openApp();
    const ID = '77700196';
    let releaseCancel!: () => void;
    const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
    let cancelCalls = 0;
    const cancelStub = vi.fn(async () => {
      cancelCalls += 1;
      if (cancelCalls === 1) await cancelGate;
      return false;
    });
    const realCancel = useAppStore.getState().cancelWorkshopDownload;
    await act(async () => {
      useAppStore.setState({
        cancelWorkshopDownload: cancelStub as never,
        downloadsById: { [ID]: { workshopId: ID, title: 'Lib Flip96', progressPercent: 40, state: 'downloading' } },
      });
    });
    try {
      const cardEl = await screen.findByText('Lib Flip96');
      const card = (cardEl.closest('.download-card') ?? cardEl.closest('article'))! as HTMLElement;
      const withinCard = within(card);
      await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Cancel download: Lib Flip96' })); });
      expect(cancelStub).toHaveBeenCalledTimes(1);
      await vi.waitFor(() => expect(withinCard.getByRole('button', { name: 'Cancel download: Lib Flip96' }).textContent).toContain('Cancelling…'));
      // Error flip while the cancel is pending: card swaps to Retry/Dismiss.
      await act(async () => {
        useAppStore.setState((s) => ({
          downloadsById: { ...s.downloadsById, [ID]: { ...s.downloadsById[ID], state: 'error', error: 'Disk full96' } },
        }));
      });
      expect(withinCard.getByRole('button', { name: 'Dismiss download: Lib Flip96' })).toBeTruthy();
      useFeedback.setState({ toasts: [] });
      const search = screen.getByRole('textbox', { name: 'Search library' }) as HTMLInputElement;
      search.focus();
      expect(document.activeElement).toBe(search);
      await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Dismiss download: Lib Flip96' })); });
      expect(useAppStore.getState().downloadsById[ID]).toBeUndefined();
      expect(screen.queryByText('Lib Flip96')).toBeNull();
      // Late settle: silent + no focus steal.
      await act(async () => { releaseCancel(); });
      await act(async () => {});
      await act(async () => {});
      expect(useFeedback.getState().toasts.some((t) => t.message.includes('not running yet'))).toBe(false);
      expect(useFeedback.getState().toasts.some((t) => t.message.includes('Could not cancel'))).toBe(false);
      expect(document.activeElement).toBe(search);
      // Fresh download, fresh cancel: flight was ended by the late settle.
      await act(async () => {
        useAppStore.setState({ downloadsById: { [ID]: { workshopId: ID, title: 'Lib Flip96', progressPercent: 10, state: 'downloading' } } });
      });
      const card2El = await screen.findByText('Lib Flip96');
      const card2 = (card2El.closest('.download-card') ?? card2El.closest('article'))! as HTMLElement;
      await act(async () => { fireEvent.click(within(card2).getByRole('button', { name: 'Cancel download: Lib Flip96' })); });
      expect(cancelStub).toHaveBeenCalledTimes(2);
    } finally {
      try { releaseCancel(); } catch { /* keep restoring */ }
      try { await act(async () => { useAppStore.setState({ cancelWorkshopDownload: realCancel }); }); } catch { /* keep restoring */ }
      expect(useAppStore.getState().cancelWorkshopDownload).toBe(realCancel);
    }
  });

  it('round-51 #96: Library DISMISS-during-cancel REJECTION twin — the late settle REJECTS (not resolves false): still silent (no not-running toast, no Could-not-cancel toast, no focus steal), the flight still ends, and a fresh cancel after a new download runs', async () => {
    await openApp();
    const ID = '77700151';
    let rejectCancel!: (e: Error) => void;
    const cancelGate = new Promise<void>((_resolve, reject) => { rejectCancel = reject; });
    let cancelCalls = 0;
    const cancelStub = vi.fn(async () => {
      cancelCalls += 1;
      if (cancelCalls === 1) await cancelGate;
      return false;
    });
    const realCancel = useAppStore.getState().cancelWorkshopDownload;
    await act(async () => {
      useAppStore.setState({
        cancelWorkshopDownload: cancelStub as never,
        downloadsById: { [ID]: { workshopId: ID, title: 'Lib RejFlip96', progressPercent: 40, state: 'downloading' } },
      });
    });
    try {
      const cardEl = await screen.findByText('Lib RejFlip96');
      const card = (cardEl.closest('.download-card') ?? cardEl.closest('article'))! as HTMLElement;
      const withinCard = within(card);
      await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Cancel download: Lib RejFlip96' })); });
      expect(cancelStub).toHaveBeenCalledTimes(1);
      await vi.waitFor(() => expect(withinCard.getByRole('button', { name: 'Cancel download: Lib RejFlip96' }).textContent).toContain('Cancelling…'));
      // Error flip while the cancel is pending: card swaps to Retry/Dismiss.
      await act(async () => {
        useAppStore.setState((s) => ({
          downloadsById: { ...s.downloadsById, [ID]: { ...s.downloadsById[ID], state: 'error', error: 'Disk full96r' } },
        }));
      });
      expect(withinCard.getByRole('button', { name: 'Dismiss download: Lib RejFlip96' })).toBeTruthy();
      useFeedback.setState({ toasts: [] });
      const search = screen.getByRole('textbox', { name: 'Search library' }) as HTMLInputElement;
      search.focus();
      expect(document.activeElement).toBe(search);
      await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Dismiss download: Lib RejFlip96' })); });
      expect(useAppStore.getState().downloadsById[ID]).toBeUndefined();
      expect(screen.queryByText('Lib RejFlip96')).toBeNull();
      // Late settle REJECTS: handled-by-dismiss silence (no toasts at all
      // about the cancel), no focus steal.
      await act(async () => { rejectCancel(new Error('cancel exploded96r')); });
      await act(async () => {});
      await act(async () => {});
      expect(useFeedback.getState().toasts.some((t) => t.message.includes('not running yet'))).toBe(false);
      expect(useFeedback.getState().toasts.some((t) => t.message.includes('Could not cancel'))).toBe(false);
      expect(useFeedback.getState().toasts.some((t) => t.message.includes('cancel exploded96r'))).toBe(false);
      expect(document.activeElement).toBe(search);
      // Fresh download, fresh cancel: the rejected late settle still ENDED
      // the flight (a stranded record would refuse/shape-shift this one).
      await act(async () => {
        useAppStore.setState({ downloadsById: { [ID]: { workshopId: ID, title: 'Lib RejFlip96', progressPercent: 10, state: 'downloading' } } });
      });
      const card2El = await screen.findByText('Lib RejFlip96');
      const card2 = (card2El.closest('.download-card') ?? card2El.closest('article'))! as HTMLElement;
      await act(async () => { fireEvent.click(within(card2).getByRole('button', { name: 'Cancel download: Lib RejFlip96' })); });
      // The fresh cancel actually REACHES the store action (a stranded
      // flight record from the rejected settle would have eaten it).
      expect(cancelStub).toHaveBeenCalledTimes(2);
    } finally {
      try { rejectCancel(new Error('cleanup96r')); } catch { /* keep restoring */ }
      try { await act(async () => { useAppStore.setState({ cancelWorkshopDownload: realCancel }); }); } catch { /* keep restoring */ }
      expect(useAppStore.getState().cancelWorkshopDownload).toBe(realCancel);
    }
  });
});

describe('round-52 #96 Library legs', () => {
  it('round-52 #96: CANCEL-during-retry + wheel-away AFTER the cancel ACK — the ack clears only the Cancelling mark (retry flight survives), a wheel outside after the ack still cancels retry settle recovery (focus stays on <body>, no reclaim, no toasts)', async () => {
    await openApp();
    const ID = '77700252';
    let releaseRetry!: () => void;
    const retryGate = new Promise<void>((resolve) => { releaseRetry = resolve; });
    let releaseCancel!: () => void;
    const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
    const cancelStub = vi.fn(async () => { await cancelGate; return true; });
    const realDownload = useAppStore.getState().downloadWorkshopItem;
    const realCancel = useAppStore.getState().cancelWorkshopDownload;
    await act(async () => {
      useAppStore.setState({
        downloadWorkshopItem: (async () => { await retryGate; }) as never,
        cancelWorkshopDownload: cancelStub as never,
        downloadsById: { [ID]: { workshopId: ID, title: 'Ack Wheel52', progressPercent: 30, state: 'error', error: 'Disk full52' } },
      });
    });
    try {
      const cardEl = await screen.findByText('Ack Wheel52');
      const card = (cardEl.closest('.download-card') ?? cardEl.closest('article'))! as HTMLElement;
      const withinCard = within(card);
      const retryBtn = withinCard.getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
      retryBtn.focus();
      expect(document.activeElement).toBe(retryBtn);
      await act(async () => { fireEvent.click(retryBtn); });
      await vi.waitFor(() => expect(withinCard.getByRole('button', { name: /^Retry download:/ }).textContent).toContain('Retrying…'));
      // Progress flips the card to downloading: Cancel appears mid-retry.
      await act(async () => {
        useAppStore.setState((s) => ({
          downloadsById: { ...s.downloadsById, [ID]: { ...s.downloadsById[ID], state: 'downloading', error: undefined } },
        }));
      });
      const cancelBtn = await withinCard.findByRole('button', { name: 'Cancel download: Ack Wheel52' });
      await act(async () => { fireEvent.click(cancelBtn); });
      expect(cancelStub).toHaveBeenCalledTimes(1);
      await vi.waitFor(() => expect(withinCard.getByRole('button', { name: 'Cancel download: Ack Wheel52' }).textContent).toContain('Cancelling…'));
      // The cancel ACK lands (resolves true): only its Cancelling mark
      // clears — the RETRY flight is still in flight behind its gate.
      useFeedback.setState({ toasts: [] });
      await act(async () => { releaseCancel(); });
      await act(async () => {});
      await act(async () => {});
      expect(withinCard.getByRole('button', { name: 'Cancel download: Ack Wheel52' }).textContent).not.toContain('Cancelling…');
      // Wheel AWAY after the ack, while the retry is still in flight:
      // the away record must still cancel the retry's settle recovery.
      const searchBox = screen.getByRole('textbox', { name: 'Search library' }) as HTMLInputElement;
      const outside = document.createElement('div');
      outside.textContent = 'elsewhere52';
      document.body.appendChild(outside);
      try {
        await act(async () => { fireEvent.wheel(outside); });
        // Disable-drop to <body> (recovery would otherwise reclaim —
        // the no-wheel control reclaims to the search box).
        searchBox.focus();
        searchBox.blur();
        expect(document.activeElement).toBe(document.body);
        await act(async () => { releaseRetry(); });
        await act(async () => {});
        await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
        expect(document.activeElement).toBe(document.body); // no reclaim after wheel-away-after-ack
        expect(document.activeElement).not.toBe(searchBox);
        expect(useFeedback.getState().toasts.some((t) => t.message.includes('not running yet'))).toBe(false);
        expect(useFeedback.getState().toasts.some((t) => t.message.includes('Could not cancel'))).toBe(false);
      } finally {
        outside.remove();
      }
    } finally {
      try { releaseCancel(); } catch { /* keep restoring */ }
      try { releaseRetry(); } catch { /* keep restoring */ }
      try {
        await act(async () => {
          useAppStore.setState({ downloadWorkshopItem: realDownload, cancelWorkshopDownload: realCancel });
        });
      } catch { /* keep restoring */ }
      expect(useAppStore.getState().downloadWorkshopItem).toBe(realDownload);
      expect(useAppStore.getState().cancelWorkshopDownload).toBe(realCancel);
    }
  });

  it('round-54 #96: HOSTILE activeElement tracker — a THROWING document.activeElement getter installed before pointerdown+click never escapes the capture trackers or the Retry handler: the retry still starts exactly once (Retrying… shown), and after the getter heals the settle lands clean with focus kept on the Retry button (no steal to body/search)', async () => {
    await openApp();
    const ID = '7770054';
    let releaseRetry!: () => void;
    const retryGate = new Promise<void>((resolve) => { releaseRetry = resolve; });
    const realDownload = useAppStore.getState().downloadWorkshopItem;
    const wrapper = vi.fn(async (id: string) => { await retryGate; void id; });
    await act(async () => {
      useAppStore.setState({
        downloadWorkshopItem: wrapper as never,
        downloadsById: { [ID]: { workshopId: ID, title: 'Hostile Focus54', progressPercent: 30, state: 'error', error: 'Disk full54' } },
      });
    });
    try {
      const cardEl = await screen.findByText('Hostile Focus54');
      const card = (cardEl.closest('.download-card') ?? cardEl.closest('article'))! as HTMLElement;
      const withinCard = within(card);
      const retryBtn = withinCard.getByRole('button', { name: /^Retry download:/ }) as HTMLButtonElement;
      retryBtn.focus();
      expect(document.activeElement).toBe(retryBtn);
      // Hostile getter: EVERY activeElement read now throws.
      Object.defineProperty(document, 'activeElement', {
        configurable: true,
        get() { throw new Error('activeElement exploded54'); },
      });
      try {
        // Pointer-trackers + click handler read activeElement guarded:
        // nothing may throw out of the dispatch, and the retry must start.
        await act(async () => {
          expect(() => fireEvent.pointerDown(retryBtn)).not.toThrow();
          expect(() => fireEvent.click(retryBtn)).not.toThrow();
        });
        await vi.waitFor(() => expect(wrapper).toHaveBeenCalledTimes(1));
        expect(wrapper).toHaveBeenCalledWith(ID);
        // Assert on the captured node: re-querying via getByRole while the
        // getter is hostile trips jsdom-internal :focus matching (harness
        // divergence), not app code.
        expect(retryBtn.textContent).toContain('Retrying…');
      } finally {
        Reflect.deleteProperty(document, 'activeElement');
      }
      // Healed: focus is still exactly where the click left it.
      expect(document.activeElement).toBe(retryBtn);
      releaseRetry();
      await act(async () => {});
      await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
      expect(document.activeElement).toBe(retryBtn);
      expect(document.activeElement).not.toBe(screen.getByRole('textbox', { name: 'Search library' }));
      expect(wrapper).toHaveBeenCalledTimes(1); // exactly one flight — hostile reads never re-entered/duplicated it
    } finally {
      Reflect.deleteProperty(document, 'activeElement');
      try { releaseRetry(); } catch { /* keep restoring */ }
      try {
        await act(async () => { useAppStore.setState({ downloadWorkshopItem: realDownload }); });
      } catch { /* keep restoring */ }
      expect(useAppStore.getState().downloadWorkshopItem).toBe(realDownload);
    }
  });

  it('round-55 #96: HOSTILE activeElement DISMISS twin — a THROWING document.activeElement getter installed before pointerdown+click never escapes the capture trackers or the Dismiss handler: the entry is removed exactly once; with the origin focus unreadable at click time the recovery cannot reclaim (focus settles on <body> after the getter heals — the healed-getter twin recovers to Search), and nothing throws', async () => {
    await openApp();
    const ID = '7770055';
    await act(async () => {
      useAppStore.setState({
        downloadsById: { [ID]: { workshopId: ID, title: 'Hostile Dismiss55', progressPercent: 30, state: 'error', error: 'Disk full55' } },
      });
    });
    try {
      const cardEl = await screen.findByText('Hostile Dismiss55');
      const card = (cardEl.closest('.download-card') ?? cardEl.closest('article'))! as HTMLElement;
      const withinCard = within(card);
      const dismissBtn = withinCard.getByRole('button', { name: /^Dismiss download:/ }) as HTMLButtonElement;
      dismissBtn.focus();
      expect(document.activeElement).toBe(dismissBtn);
      Object.defineProperty(document, 'activeElement', {
        configurable: true,
        get() { throw new Error('activeElement exploded55'); },
      });
      try {
        await act(async () => {
          expect(() => fireEvent.pointerDown(dismissBtn)).not.toThrow();
          expect(() => fireEvent.click(dismissBtn)).not.toThrow();
        });
        await act(async () => {});
        // Removed exactly once despite every activeElement read throwing.
        expect(useAppStore.getState().downloadsById[ID]).toBeUndefined();
        expect(screen.queryByText('Hostile Dismiss55')).toBeNull();
      } finally {
        Reflect.deleteProperty(document, 'activeElement');
      }
      await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
      await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
      expect(document.activeElement).toBe(document.body); // origin unreadable at click: no reclaim, browser-default settle
    } finally {
      Reflect.deleteProperty(document, 'activeElement');
      try {
        await act(async () => { useAppStore.setState({ downloadsById: {} }); });
      } catch { /* keep restoring */ }
    }
  });
});
