// @vitest-environment jsdom
// tests/steamAuthModal.test.tsx — QR matrix rendering & 2FA flow
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';

// Real sign-ins wait for the phone or a Steam Guard code, so keep them pending.
const defaultInvoke = async (cmd: string, _args?: unknown): Promise<unknown> =>
  cmd.startsWith('steam_login') ? new Promise(() => {}) : null;
const invokeMock = vi.fn(defaultInvoke);
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
  convertFileSrc: (p: string) => p,
}));
const listeners = new Map<string, (e: { payload: never }) => void>();
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async (event: string, cb: (e: { payload: never }) => void) => { listeners.set(event, cb); return () => {}; }),
  emit: vi.fn(async () => undefined),
}));

/** Wire the real store listeners, serving just enough canned refreshAll data for initAppListeners. */
async function initStoreListeners() {
  listeners.clear();
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'photo_get_status') return { filterMode: 'all', featuredOnly: false, unusedQueue: [], favoritePhotos: [], currentPhotoByMonitor: {}, cachedBytes: 0, maxCacheBytes: 1, historyCount: 0, blacklistCount: 0, isRefilling: false, rateLimitRemaining: 100 };
    if (cmd === 'monitors_list') return [{ monitorId: 'M1', userPaused: false }];
    if (cmd === 'library_list_wallpapers' || cmd === 'playlist_list' || cmd === 'photo_list_albums') return [];
    if (cmd === 'settings_get') return {};
    if (cmd === 'steam_account') return null;
    if (cmd === 'wallpaper_list_presets') return {};
    return defaultInvoke(cmd);
  });
  const unlisten = await useAppStore.getState().initAppListeners();
  return () => { unlisten(); invokeMock.mockImplementation(defaultInvoke); };
}

import { SteamAuthModal } from '../src/components/SteamAuthModal';
import { useAppStore } from '../src/store/useAppStore';
import { buildDemoQrMatrix } from '../src/dev/mockTauri';

interface FakeCtx {
  fillStyle: string;
  rects: Array<{ style: string; x: number; y: number; w: number; h: number }>;
  fillRect: (x: number, y: number, w: number, h: number) => void;
}

let ctx: FakeCtx;
const initial = useAppStore.getState();

beforeEach(() => {
  invokeMock.mockClear();
  invokeMock.mockImplementation(defaultInvoke);
  listeners.clear();
  useAppStore.setState(initial, true);
  ctx = {
    fillStyle: '',
    rects: [],
    fillRect(x, y, w, h) {
      this.rects.push({ style: this.fillStyle, x, y, w, h });
    },
  };
  vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(
    () => ctx as unknown as CanvasRenderingContext2D
  );
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe('<SteamAuthModal />', () => {
  it('renders nothing while closed', () => {
    const { container } = render(<SteamAuthModal />);
    expect(container.innerHTML).toBe('');
  });

  it('is an accessible dialog: labelled, modal, focused, closes on Escape', async () => {
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    const dialog = screen.getByRole('dialog', { name: 'Sign in to Steam' });
    expect(dialog.getAttribute('aria-modal')).toBe('true');
    expect(dialog.contains(document.activeElement)).toBe(true);
    expect((dialog as HTMLElement).style.width).toContain('min(420px');
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(useAppStore.getState().authModalOpen).toBe(false);
  });

  it('waits for "Show QR code" before starting a QR login session', async () => {
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    expect(invokeMock).not.toHaveBeenCalled();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
    expect(invokeMock).toHaveBeenCalledWith('steam_login_qr', undefined);
    expect(screen.getByText('Generating Steam QR session...')).toBeTruthy();
  });

  it('paints every dark module of the bool matrix with a 4-module quiet zone', async () => {
    const matrix = [
      [true, false, true],
      [false, true, false],
      [true, true, false],
    ];
    await act(async () => {
      useAppStore.setState({ authModalOpen: true, qrMatrix: matrix });
      render(<SteamAuthModal />);
    });
    const canvas = document.querySelector('canvas')!;
    // (cols + 2 * quietZone) * modulePx = (3 + 8) * 5
    expect(canvas.width).toBe(55);
    expect(canvas.height).toBe(55);

    const [background, ...modules] = ctx.rects;
    expect(background).toEqual({ style: '#ffffff', x: 0, y: 0, w: 55, h: 55 });
    const expected = matrix.flatMap((row, r) =>
      row.flatMap((on, c) => (on ? [{ style: '#090b12', x: (c + 4) * 5, y: (r + 4) * 5, w: 5, h: 5 }] : []))
    );
    expect(modules).toEqual(expected);
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it('handles a full-size QR matrix (finder patterns included)', async () => {
    const matrix = buildDemoQrMatrix(29);
    await act(async () => {
      useAppStore.setState({ authModalOpen: true, qrMatrix: matrix });
      render(<SteamAuthModal />);
    });
    const dark = matrix.flat().filter(Boolean).length;
    expect(ctx.rects.length).toBe(dark + 1);
    expect(document.querySelector('canvas')!.width).toBe((29 + 8) * 5);
    // Assert on the painted pixels (the fake-context fillRect calls), not
    // the fixture matrix: finder patterns are 7×7 with a dark border ring,
    // a white ring (Chebyshev distance 2 from centre), and a dark centre.
    const painted = new Set(ctx.rects.slice(1).map((r) => `${r.x},${r.y}`));
    for (const r of ctx.rects.slice(1)) {
      expect(r.style).toBe('#090b12');
      expect([r.w, r.h]).toEqual([5, 5]);
    }
    const darkAt = (c: number, row: number) => painted.has(`${(c + 4) * 5},${(row + 4) * 5}`);
    // Top-left finder (origin 0,0): border dark, ring-2 white, centre dark.
    expect(darkAt(0, 0)).toBe(true);
    expect(darkAt(6, 0)).toBe(true);
    expect(darkAt(0, 6)).toBe(true);
    expect(darkAt(1, 1)).toBe(false);
    expect(darkAt(3, 3)).toBe(true);
    expect(darkAt(2, 2)).toBe(true);
    // Top-right finder (origin col 22) and bottom-left finder (origin row 22).
    expect(darkAt(22, 0)).toBe(true);
    expect(darkAt(28, 0)).toBe(true);
    expect(darkAt(25, 3)).toBe(true);
    expect(darkAt(0, 22)).toBe(true);
    expect(darkAt(0, 28)).toBe(true);
    expect(darkAt(3, 25)).toBe(true);
  });

  it('submits credentials, then the Steam Guard code', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true, qrMatrix: [[true]] });
        render(<SteamAuthModal />);
      });
      fireEvent.click(screen.getByText('Username and code'));
      // A 2FA prompt from a finished/replaced sign-in must not hijack this form.
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'email', prompt: 'Too early' } } as never);
      });
      expect(screen.queryByText('Too early')).toBeNull();
      fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
      await act(async () => {
        fireEvent.click(screen.getByText('Sign In'));
      });
      expect(invokeMock).toHaveBeenCalledWith('steam_login_credentials', { username: 'ian', password: 'pw' });
      expect(useAppStore.getState().steamSigningIn).toBe(true);

      // The backend asks for a Guard code on the running sign-in; the store listener shows it.
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'email', prompt: 'Check your email' } } as never);
      });
      expect(screen.getByText('Check your email')).toBeTruthy();
      fireEvent.change(screen.getByPlaceholderText('Email Steam Guard Code'), { target: { value: 'AB12C' } });
      await act(async () => {
        fireEvent.click(screen.getByText('Verify code'));
      });
      expect(invokeMock).toHaveBeenCalledWith('steam_submit_2fa_code', { code: 'AB12C' });
      expect(useAppStore.getState().need2Fa).toBeNull();
      expect(screen.queryByText('Check your email')).toBeNull();
      // Verifying the code does NOT end the sign-in: the credentials
      // login is still pending (its invoke never resolved), so the
      // signing-in state must STAY true until that account lands — a
      // verify-success that cleared it would re-enable the modal's
      // tabs/inputs mid-login.
      expect(useAppStore.getState().steamSigningIn).toBe(true);
    } finally {
      unlisten();
    }
  });

  it('shows a QR matrix only from the running sign-in event', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true });
        render(<SteamAuthModal />);
      });
      await act(async () => {
        listeners.get('steam-auth://qr-matrix')!({ payload: { matrix: [[true, false], [false, true]] } } as never);
      });
      expect(document.querySelector('canvas')).toBeNull();
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
      expect(useAppStore.getState().steamSigningIn).toBe(true);
      await act(async () => {
        listeners.get('steam-auth://qr-matrix')!({ payload: { matrix: [[true, false], [false, true]] } } as never);
      });
      expect(document.querySelector('canvas')).toBeTruthy();
      // Background plus the two dark modules of the matrix just dispatched.
      expect(ctx.rects).toHaveLength(3);
    } finally {
      unlisten();
    }
  });

  it('Close resets QR/2FA state', async () => {
    let view: ReturnType<typeof render>;
    await act(async () => {
      useAppStore.setState({
        authModalOpen: true,
        qrMatrix: [[true]],
        need2Fa: { kind: 'email', prompt: 'Check your email' },
      });
      view = render(<SteamAuthModal />);
    });
    // The stale 2FA prompt is actually showing before the close.
    fireEvent.click(screen.getByText('Username and code'));
    expect(screen.getByText('Check your email')).toBeTruthy();
    fireEvent.click(screen.getByText('Close'));
    expect(useAppStore.getState()).toMatchObject({ authModalOpen: false, qrMatrix: null, need2Fa: null });
    // Reopen the way App does it: the modal is UNMOUNTED while closed
    // ({authOpen && <SteamAuthModal/>} inside its keyed boundary), so
    // reopening is a fresh REMOUNT with fresh local state — not the same
    // mounted instance toggling authModalOpen. Pin that lifecycle: the
    // remounted modal starts on the default QR tab (local tab state
    // reset by the unmount), and switching to the password tab shows no
    // stale prompt.
    view!.unmount();
    await act(async () => { useAppStore.setState({ authModalOpen: true }); });
    await act(async () => { render(<SteamAuthModal />); });
    expect(screen.queryByText('Check your email')).toBeNull();
    expect(screen.getByRole('button', { name: 'Show QR code' })).toBeTruthy();
    expect(screen.queryByPlaceholderText('Steam Username')).toBeNull();
    fireEvent.click(screen.getByText('Username and code'));
    expect(screen.getByPlaceholderText('Steam Username')).toBeTruthy();
  });

  it('Close stops a running QR sign-in', async () => {
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
    expect(useAppStore.getState().steamSigningIn).toBe(true);
    fireEvent.click(screen.getByText('Close'));
    expect(invokeMock).toHaveBeenCalledWith('steam_cancel_login', undefined);
    expect(useAppStore.getState().steamSigningIn).toBe(false);
  });

  it('a late QR REJECTION from a closed attempt does not clobber the reopened attempt', async () => {
    let rejectFirst!: (err: Error) => void;
    invokeMock.mockImplementationOnce(() => new Promise((_resolve, reject) => { rejectFirst = reject; }));
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
    expect(useAppStore.getState().steamSigningIn).toBe(true);
    // Close (cancels attempt 1), reopen, and start attempt 2 (pending forever
    // under the default invoke) — attempt 2 now owns the modal state.
    fireEvent.click(screen.getByText('Close'));
    expect(useAppStore.getState().steamSigningIn).toBe(false);
    await act(async () => { useAppStore.setState({ authModalOpen: true }); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
    expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true, authModalOpen: true });
    // Attempt 1 now rejects late: its error is stale and must not land on
    // attempt 2 (no error alert state, still signing in, modal still open).
    await act(async () => { rejectFirst(new Error('QR session expired')); });
    expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true, authModalOpen: true, steamAccount: null });
    expect(useAppStore.getState().steamAuthError).toBeNull();
    expect(screen.getByText('Generating Steam QR session...')).toBeTruthy();
  });

  it('a late QR RESOLUTION from a closed attempt does not clobber the reopened attempt', async () => {
    let resolveFirst!: (account: string) => void;
    invokeMock.mockImplementationOnce(() => new Promise((resolve) => { resolveFirst = resolve; }));
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
    expect(useAppStore.getState().steamSigningIn).toBe(true);
    fireEvent.click(screen.getByText('Close'));
    await act(async () => { useAppStore.setState({ authModalOpen: true }); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
    expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true, authModalOpen: true });
    // Attempt 1 resolves late with an account: stale success must not sign
    // in, close the modal, or clear attempt 2's signing-in state.
    await act(async () => { resolveFirst('ian'); });
    expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true, authModalOpen: true, steamAccount: null });
    expect(screen.getByText('Generating Steam QR session...')).toBeTruthy();
  });

  it('a late CREDENTIALS resolution from a closed attempt does not clobber the reopened attempt', async () => {
    let resolveFirst!: (account: string) => void;
    let credentialsCalls = 0;
    invokeMock.mockImplementation(async (cmd: string, _args?: unknown) => {
      if (cmd === 'steam_login_credentials') {
        credentialsCalls += 1;
        if (credentialsCalls === 1) return new Promise<string>((resolve) => { resolveFirst = resolve; });
        return new Promise<string>(() => {}); // attempt 2 stays pending
      }
      return defaultInvoke(cmd);
    });
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    fireEvent.click(screen.getByText('Username and code'));
    fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
    fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
    await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
    expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true, authModalOpen: true });
    // Close attempt 1, reopen, and start a SECOND credentials attempt.
    fireEvent.click(screen.getByText('Close'));
    await act(async () => { useAppStore.setState({ authModalOpen: true }); });
    fireEvent.click(screen.getByText('Username and code'));
    fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
    fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw2' } });
    await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
    expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true, authModalOpen: true });
    // Attempt 1 now resolves late with an account: stale success must not
    // sign in, close the modal, or clear attempt 2's signing-in state.
    await act(async () => { resolveFirst('ian'); });
    expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true, authModalOpen: true, steamAccount: null });
    expect(useAppStore.getState().steamAuthError).toBeNull();
  });

  it('a late CREDENTIALS REJECT from a closed attempt does not clobber the reopened attempt (no stale error)', async () => {
    let rejectFirst!: (error: Error) => void;
    let credentialsCalls = 0;
    invokeMock.mockImplementation(async (cmd: string, _args?: unknown) => {
      if (cmd === 'steam_login_credentials') {
        credentialsCalls += 1;
        if (credentialsCalls === 1) return new Promise<string>((_resolve, reject) => { rejectFirst = reject; });
        return new Promise<string>(() => {}); // attempt 2 stays pending
      }
      return defaultInvoke(cmd);
    });
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    fireEvent.click(screen.getByText('Username and code'));
    fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
    fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
    await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
    expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true, authModalOpen: true });
    // Close attempt 1, reopen, and start a SECOND credentials attempt.
    fireEvent.click(screen.getByText('Close'));
    await act(async () => { useAppStore.setState({ authModalOpen: true }); });
    fireEvent.click(screen.getByText('Username and code'));
    fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
    fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw2' } });
    await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
    expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true, authModalOpen: true });
    // Attempt 1 now REJECTS late: the stale failure must not surface its
    // error, sign attempt 2 out, or close the reopened modal.
    await act(async () => { rejectFirst(new Error('old attempt rejected')); });
    expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true, authModalOpen: true, steamAccount: null });
    expect(useAppStore.getState().steamAuthError).toBeNull();
    expect(screen.queryByRole('alert')).toBeNull();
  });

  it('a late 2FA REJECT from a closed attempt does not clear the new attempt\'s verifying state or show its stale error', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true });
        render(<SteamAuthModal />);
      });
      fireEvent.click(screen.getByText('Username and code'));
      fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'Old attempt code' } } as never);
      });
      // Old attempt submits a code, held pending (verifying), then closes.
      let rejectOldSubmit!: (error: Error) => void;
      invokeMock.mockImplementationOnce(() => new Promise<void>((_resolve, reject) => { rejectOldSubmit = reject; }));
      fireEvent.change(screen.getByPlaceholderText('Authenticator 2FA Code'), { target: { value: 'OLD12' } });
      await act(async () => { fireEvent.click(screen.getByText('Verify code')); });
      expect((screen.getByRole('button', { name: 'Verifying…' }) as HTMLButtonElement).disabled).toBe(true);
      fireEvent.click(screen.getByText('Close'));
      // Reopen, start attempt 2 (credentials), get ITS prompt, and submit
      // ITS code — verifying now belongs to attempt 2 alone.
      await act(async () => { useAppStore.setState({ authModalOpen: true }); });
      fireEvent.click(screen.getByText('Username and code'));
      fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw2' } });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'New attempt code' } } as never);
      });
      let resolveNewSubmit!: () => void;
      invokeMock.mockImplementationOnce(() => new Promise<void>((resolve) => { resolveNewSubmit = resolve; }));
      fireEvent.change(screen.getByPlaceholderText('Authenticator 2FA Code'), { target: { value: 'NEW12' } });
      await act(async () => { fireEvent.click(screen.getByText('Verify code')); });
      expect((screen.getByRole('button', { name: 'Verifying…' }) as HTMLButtonElement).disabled).toBe(true);
      // The OLD attempt's submit REJECTS late: it must neither clear attempt
      // 2's verifying latch (the component attempt guard) nor publish its
      // error (the store run guard).
      await act(async () => { rejectOldSubmit(new Error('old code rejected')); });
      expect(useAppStore.getState().need2Fa).toMatchObject({ prompt: 'New attempt code' });
      expect(useAppStore.getState().steamAuthError).toBeNull();
      expect(screen.queryByRole('alert')).toBeNull();
      expect((screen.getByRole('button', { name: 'Verifying…' }) as HTMLButtonElement).disabled).toBe(true);
      // Attempt 2's own submit settling clears verifying normally.
      await act(async () => { resolveNewSubmit(); });
      expect(useAppStore.getState().steamAuthError).toBeNull();
      expect(screen.queryByRole('button', { name: 'Verifying…' })).toBeNull();
    } finally {
      unlisten();
    }
  });

  it('a late 2FA submit settle from a closed attempt does not clear the reopened attempt\'s prompt', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true });
        render(<SteamAuthModal />);
      });
      fireEvent.click(screen.getByText('Username and code'));
      fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      expect(useAppStore.getState().steamSigningIn).toBe(true);
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'Old attempt code' } } as never);
      });
      expect(screen.getByText('Old attempt code')).toBeTruthy();
      // Submit the old attempt's code with its backend call held pending.
      let resolveSubmit!: () => void;
      invokeMock.mockImplementationOnce(() => new Promise<void>((resolve) => { resolveSubmit = resolve; }));
      fireEvent.change(screen.getByPlaceholderText('Authenticator 2FA Code'), { target: { value: 'OLD12' } });
      await act(async () => { fireEvent.click(screen.getByText('Verify code')); });
      // Close attempt 1, reopen, start attempt 2 (QR, pending), and let ITS
      // 2FA prompt arrive.
      fireEvent.click(screen.getByText('Close'));
      await act(async () => { useAppStore.setState({ authModalOpen: true }); });
      fireEvent.click(screen.getByText('Steam app (QR)'));
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
      expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true, authModalOpen: true });
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'New attempt code' } } as never);
      });
      expect(useAppStore.getState().need2Fa).toMatchObject({ prompt: 'New attempt code' });
      // The OLD attempt's 2FA submit settles now: success must not clear the
      // new attempt's prompt (the run guard captured at submit time).
      await act(async () => { resolveSubmit(); });
      expect(useAppStore.getState().need2Fa).toMatchObject({ prompt: 'New attempt code' });
      expect(useAppStore.getState().steamAuthError).toBeNull();
    } finally {
      unlisten();
    }
  });

  it('events from the old attempt are dropped in the window while steam_cancel_login is still pending on reopen', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true });
        render(<SteamAuthModal />);
      });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
      expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true });
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_qr')).toHaveLength(1);
      // Hold the backend cancellation pending, then close and reopen.
      let releaseCancel!: () => void;
      const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'steam_cancel_login') { await cancelGate; return null; }
        if (cmd === 'steam_login_qr') return new Promise<string>(() => {});
        return null;
      });
      fireEvent.click(screen.getByText('Close'));
      expect(invokeMock).toHaveBeenCalledWith('steam_cancel_login', undefined);
      await act(async () => { useAppStore.setState({ authModalOpen: true }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
      // The new attempt must NOT publish yet: it awaits the pending cancel,
      // so no second QR login has started and signing-in is still false.
      expect(useAppStore.getState().steamSigningIn).toBe(false);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_qr')).toHaveLength(1);
      // …but the modal's local starting-attempt flag covers this window:
      // BOTH tabs stay disabled while the superseding attempt awaits the
      // cancel, even though steamSigningIn reads false (deleting the
      // startingAttempt half of tabsDisabled would re-enable them here).
      expect(screen.getByRole('button', { name: 'Steam app (QR)' })).toHaveProperty('disabled', true);
      expect(screen.getByRole('button', { name: 'Username and code' })).toHaveProperty('disabled', true);
      // Old-attempt events arriving in this window are dropped, not shown.
      await act(async () => {
        listeners.get('steam-auth://qr-matrix')!({ payload: { matrix: [[true]] } } as never);
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'email', prompt: 'Stale window prompt' } } as never);
      });
      expect(useAppStore.getState()).toMatchObject({ qrMatrix: null, need2Fa: null });
      expect(document.querySelector('canvas')).toBeNull();
      expect(screen.queryByText('Stale window prompt')).toBeNull();
      // Settle the cancel: the new attempt now publishes and starts its QR
      // login, and ITS events land normally.
      await act(async () => { releaseCancel(); });
      await vi.waitFor(() => expect(useAppStore.getState().steamSigningIn).toBe(true));
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_qr')).toHaveLength(2);
      await act(async () => {
        listeners.get('steam-auth://qr-matrix')!({ payload: { matrix: [[false, true]] } } as never);
      });
      expect(useAppStore.getState().qrMatrix).toEqual([[false, true]]);
      expect(document.querySelector('canvas')).toBeTruthy();
    } finally {
      unlisten();
    }
  });

  it('closing during the cancel await does not resurrect the superseded attempt when the cancel settles', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true });
        render(<SteamAuthModal />);
      });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
      expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true });
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_qr')).toHaveLength(1);
      // Hold the backend cancellation pending, close, reopen, and start a
      // NEW attempt — which now waits on that same pending cancel.
      let releaseCancel!: () => void;
      const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'steam_cancel_login') { await cancelGate; return null; }
        if (cmd === 'steam_login_qr') return new Promise<string>(() => {});
        return null;
      });
      fireEvent.click(screen.getByText('Close'));
      expect(invokeMock).toHaveBeenCalledWith('steam_cancel_login', undefined);
      await act(async () => { useAppStore.setState({ authModalOpen: true }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
      // The new attempt is awaiting the cancel: it has not published yet.
      expect(useAppStore.getState().steamSigningIn).toBe(false);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_qr')).toHaveLength(1);
      // CLOSE again during that await: this supersedes/bumps the run past
      // the awaiting attempt's invalidated token.
      fireEvent.click(screen.getByText('Close'));
      expect(useAppStore.getState()).toMatchObject({ steamSigningIn: false, authModalOpen: false });
      // The cancel settles now: the superseded attempt must NOT resurrect —
      // no signing-in publish, no second QR login invoke, no reopened modal.
      await act(async () => { releaseCancel(); });
      await act(async () => {});
      expect(useAppStore.getState()).toMatchObject({ steamSigningIn: false, authModalOpen: false, qrMatrix: null, steamAccount: null });
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_qr')).toHaveLength(1);
      expect(screen.queryByRole('dialog')).toBeNull();
    } finally {
      unlisten();
    }
  });

  it('SUPERSEDING a sign-in that is still awaiting the cancel settlement: the superseded attempt never publishes or invokes', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true });
        render(<SteamAuthModal />);
      });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
      expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true });
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_qr')).toHaveLength(1);
      // Hold the backend cancellation pending; close + reopen + Show QR
      // starts attempt 2, which now AWAITS that same pending cancel before
      // it may publish its token or invoke (attempt 1's events are untagged).
      let releaseCancel!: () => void;
      const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'steam_cancel_login') { await cancelGate; return null; }
        if (cmd === 'steam_login_qr') return new Promise<string>(() => {});
        return null;
      });
      fireEvent.click(screen.getByText('Close'));
      expect(invokeMock).toHaveBeenCalledWith('steam_cancel_login', undefined);
      await act(async () => { useAppStore.setState({ authModalOpen: true }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
      // Attempt 2 is awaiting the cancel: unpublished, no second invoke yet.
      expect(useAppStore.getState().steamSigningIn).toBe(false);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_qr')).toHaveLength(1);
      const attempt2Token = useAppStore.getState().steamLoginAttempt;
      // SUPERSEDE attempt 2 while it is still awaiting: signingIn reads false
      // during the await, so the Show QR button is live again — clicking it
      // starts attempt 3, which bumps the run past attempt 2's token.
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
      expect(useAppStore.getState().steamLoginAttempt).not.toBe(attempt2Token);
      expect(useAppStore.getState().steamSigningIn).toBe(false);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_qr')).toHaveLength(1);
      // The cancel settles: attempt 2 must return null at its stale-token
      // guard (no publish, no invoke); only attempt 3 publishes and invokes
      // — exactly ONE new QR login, not two.
      await act(async () => { releaseCancel(); });
      await vi.waitFor(() => expect(useAppStore.getState().steamSigningIn).toBe(true));
      expect(useAppStore.getState()).toMatchObject({ authModalOpen: true });
      expect(useAppStore.getState().steamLoginAttempt).not.toBe(attempt2Token);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_qr')).toHaveLength(2);
      expect(useAppStore.getState().steamAccount).toBeNull();
    } finally {
      unlisten();
    }
  });

  it('credentials path: a sign-in submitted while steam_cancel_login is still pending does not publish or invoke until the cancel settles', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true });
        render(<SteamAuthModal />);
      });
      fireEvent.click(screen.getByText('Username and code'));
      fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      expect(useAppStore.getState().steamSigningIn).toBe(true);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_credentials')).toHaveLength(1);
      // Hold the backend cancellation pending, then close and reopen.
      let releaseCancel!: () => void;
      const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'steam_cancel_login') { await cancelGate; return null; }
        if (cmd === 'steam_login_credentials') return new Promise<string>(() => {});
        return null;
      });
      fireEvent.click(screen.getByText('Close'));
      expect(invokeMock).toHaveBeenCalledWith('steam_cancel_login', undefined);
      await act(async () => { useAppStore.setState({ authModalOpen: true }); });
      fireEvent.click(screen.getByText('Username and code'));
      fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw2' } });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      // Cancel-window (credentials path, mirroring the QR pin): the new
      // attempt must NOT publish signing-in nor invoke credentials behind
      // the still-dying previous attempt, and stale events stay dropped.
      expect(useAppStore.getState().steamSigningIn).toBe(false);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_credentials')).toHaveLength(1);
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'email', prompt: 'Stale window prompt' } } as never);
      });
      expect(useAppStore.getState().need2Fa).toBeNull();
      // Settle the cancel: the credentials attempt now publishes and invokes.
      await act(async () => { releaseCancel(); });
      await vi.waitFor(() => expect(useAppStore.getState().steamSigningIn).toBe(true));
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_credentials')).toHaveLength(2);
    } finally {
      unlisten();
    }
  });

  it('credentials path: a credentials attempt SUPERSEDED during the cancel window returns null at its guard — it never publishes or invokes when the cancel settles', async () => {
    // Null-guard variant of the cancel-window pin above (mirroring the QR
    // supersede pin): attempt 2 is submitted while the previous attempt's
    // cancellation is still pending, then attempt 3 supersedes it BEFORE
    // the cancel settles. When the cancel finally settles, attempt 2's
    // beginSteamLoginAttempt must come back null (run moved) and the
    // credentials path must return silently — publishing attempt 2 (or
    // invoking with its pw2 password) would resurrect a dead attempt.
    const unlisten = await initStoreListeners();
    try {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true });
        render(<SteamAuthModal />);
      });
      fireEvent.click(screen.getByText('Username and code'));
      fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      expect(useAppStore.getState().steamSigningIn).toBe(true);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_credentials')).toHaveLength(1);
      // Hold the backend cancellation pending, then close and reopen.
      let releaseCancel!: () => void;
      const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'steam_cancel_login') { await cancelGate; return null; }
        if (cmd === 'steam_login_credentials') return new Promise<string>(() => {});
        return null;
      });
      fireEvent.click(screen.getByText('Close'));
      expect(invokeMock).toHaveBeenCalledWith('steam_cancel_login', undefined);
      await act(async () => { useAppStore.setState({ authModalOpen: true }); });
      fireEvent.click(screen.getByText('Username and code'));
      fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw2' } });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      // Attempt 2 is awaiting the cancel: unpublished, no invoke yet.
      expect(useAppStore.getState().steamSigningIn).toBe(false);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_credentials')).toHaveLength(1);
      const attempt2Token = useAppStore.getState().steamLoginAttempt;
      // SUPERSEDE attempt 2 while it awaits: the form is live again
      // (signingIn reads false), so a fresh submit with pw3 starts attempt 3
      // and bumps the run past attempt 2's token.
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw3' } });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      expect(useAppStore.getState().steamLoginAttempt).not.toBe(attempt2Token);
      expect(useAppStore.getState().steamSigningIn).toBe(false);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_credentials')).toHaveLength(1);
      // The cancel settles: attempt 2 must return null at its guard (no
      // publish, no pw2 invoke); only attempt 3 publishes and invokes.
      await act(async () => { releaseCancel(); });
      await vi.waitFor(() => expect(useAppStore.getState().steamSigningIn).toBe(true));
      const credentialPasswords = invokeMock.mock.calls
        .filter(([cmd]) => cmd === 'steam_login_credentials')
        .map(([, args]) => (args as { password?: string }).password);
      expect(credentialPasswords).toEqual(['pw', 'pw3']);
      expect(useAppStore.getState().steamAccount).toBeNull();
    } finally {
      unlisten();
    }
  });

  it('a REJECTED steam_cancel_login during reopen is swallowed: the new attempt still publishes and starts (no stale auth error)', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true });
        render(<SteamAuthModal />);
      });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
      expect(useAppStore.getState().steamSigningIn).toBe(true);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_qr')).toHaveLength(1);
      // Hold the cancellation, then REJECT it: cancelSteamLoginBackend must
      // swallow the rejection (the attempt is dead either way) so awaiting
      // it neither blocks nor errors the superseding attempt.
      let rejectCancel!: (error: Error) => void;
      const cancelGate = new Promise<void>((_resolve, reject) => { rejectCancel = reject; });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'steam_cancel_login') { await cancelGate; return null; }
        if (cmd === 'steam_login_qr') return new Promise<string>(() => {});
        return null;
      });
      fireEvent.click(screen.getByText('Close'));
      await act(async () => { useAppStore.setState({ authModalOpen: true }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
      expect(useAppStore.getState().steamSigningIn).toBe(false);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_qr')).toHaveLength(1);
      await act(async () => { rejectCancel(new Error('cancel backend down')); });
      // The new attempt publishes and starts despite the cancel rejection,
      // and the cancel error never surfaces as a Steam auth error/alert.
      await vi.waitFor(() => expect(useAppStore.getState().steamSigningIn).toBe(true));
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_qr')).toHaveLength(2);
      expect(useAppStore.getState().steamAuthError).toBeNull();
      expect(screen.queryByRole('alert')).toBeNull();
      expect(screen.getByText('Generating Steam QR session...')).toBeTruthy();
    } finally {
      unlisten();
    }
  });

  it('shows the QR error alert and offers New QR code retry when the QR session is rejected', async () => {
    invokeMock.mockImplementationOnce(async () => { throw new Error('QR session expired'); });
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
    // Driven through the modal: the rejection lands in the store and renders
    // as the alert, with the retry offered as "New QR code".
    expect(await screen.findByRole('alert', {}, { timeout: 5000 })).toBeTruthy();
    expect(screen.getByRole('alert').textContent).toContain('QR session expired');
    expect(useAppStore.getState()).toMatchObject({ steamSigningIn: false, qrMatrix: null });
    // The retry starts a fresh session (the default pending invoke now).
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'New QR code' })); });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_qr')).toHaveLength(2);
    expect(useAppStore.getState().steamSigningIn).toBe(true);
    expect(screen.getByText('Generating Steam QR session...')).toBeTruthy();
  });

  it('shows the credentials error alert when the sign-in is rejected', async () => {
    invokeMock.mockImplementationOnce(async () => { throw new Error('bad password'); });
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    fireEvent.click(screen.getByText('Username and code'));
    fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
    fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'wrong' } });
    await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
    expect(await screen.findByRole('alert', {}, { timeout: 5000 })).toBeTruthy();
    expect(screen.getByRole('alert').textContent).toContain('bad password');
    expect(useAppStore.getState().steamSigningIn).toBe(false);
    // The form is usable again (password cleared, Sign In enabled).
    expect((screen.getByPlaceholderText('Steam Password') as HTMLInputElement).value).toBe('');
    expect((screen.getByRole('button', { name: 'Sign In' }) as HTMLButtonElement).disabled).toBe(false);
  });

  it('shows the 2FA error alert when the submitted code is rejected', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true });
        render(<SteamAuthModal />);
      });
      fireEvent.click(screen.getByText('Username and code'));
      fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      expect(useAppStore.getState().steamSigningIn).toBe(true);
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'Enter the code' } } as never);
      });
      expect(screen.getByText('Enter the code')).toBeTruthy();
      fireEvent.change(screen.getByPlaceholderText('Authenticator 2FA Code'), { target: { value: 'WRONG1' } });
      invokeMock.mockImplementationOnce(async () => { throw new Error('Incorrect code'); });
      await act(async () => { fireEvent.click(screen.getByText('Verify code')); });
      expect(await screen.findByRole('alert', {}, { timeout: 5000 })).toBeTruthy();
      expect(screen.getByRole('alert').textContent).toContain('Incorrect code');
      // The prompt stays up for another try and the spinner is released.
      expect(screen.getByText('Enter the code')).toBeTruthy();
      expect((screen.getByRole('button', { name: 'Verify code' }) as HTMLButtonElement).disabled).toBe(false);
      // The underlying sign-in is still running (a rejected code does not end
      // it): steamSigningIn remains true so a follow-up need-2fa event lands.
      expect(useAppStore.getState().steamSigningIn).toBe(true);
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'Enter the fresh code' } } as never);
      });
      expect(screen.getByText('Enter the fresh code')).toBeTruthy();
      expect(screen.queryByText('Enter the code')).toBeNull();
      expect(useAppStore.getState().steamSigningIn).toBe(true);
      expect(useAppStore.getState().need2Fa).toMatchObject({ prompt: 'Enter the fresh code' });
    } finally {
      unlisten();
    }
  });

  it('clears typed password and 2FA code on close, verified on reopen', async () => {
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    fireEvent.click(screen.getByText('Username and code'));
    fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
    fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'secret' } });
    expect((screen.getByPlaceholderText('Steam Password') as HTMLInputElement).value).toBe('secret');
    fireEvent.click(screen.getByText('Close'));
    expect(useAppStore.getState().authModalOpen).toBe(false);
    await act(async () => { useAppStore.setState({ authModalOpen: true }); });
    fireEvent.click(screen.getByText('Username and code'));
    expect((screen.getByPlaceholderText('Steam Username') as HTMLInputElement).value).toBe('');
    expect((screen.getByPlaceholderText('Steam Password') as HTMLInputElement).value).toBe('');
    // Same for a typed 2FA code: show a prompt, type, close, reopen with a
    // fresh prompt — the code field must start empty.
    await act(async () => { useAppStore.setState({ need2Fa: { kind: 'totp', prompt: 'Enter the code' } }); });
    fireEvent.change(screen.getByPlaceholderText('Authenticator 2FA Code'), { target: { value: 'AB12C' } });
    expect((screen.getByPlaceholderText('Authenticator 2FA Code') as HTMLInputElement).value).toBe('AB12C');
    fireEvent.click(screen.getByText('Close'));
    await act(async () => { useAppStore.setState({ authModalOpen: true, need2Fa: { kind: 'totp', prompt: 'Enter the code again' } }); });
    fireEvent.click(screen.getByText('Username and code'));
    expect((screen.getByPlaceholderText('Authenticator 2FA Code') as HTMLInputElement).value).toBe('');
  });

  it('closes and shows the account when the CURRENT credentials attempt resolves', async () => {
    // The credentials twin of the QR-approve pin below: the phone-approve
    // path proves the QR attempt's success lands; this proves the
    // password attempt's success (steam_login_credentials resolving with
    // the account name) signs in and closes too.
    let approve!: (account: string) => void;
    invokeMock.mockImplementationOnce(() => new Promise<string>((resolve) => { approve = resolve; }));
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    fireEvent.click(screen.getByText('Username and code'));
    fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
    fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
    await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
    expect(invokeMock).toHaveBeenCalledWith('steam_login_credentials', { username: 'ian', password: 'pw' });
    expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true, authModalOpen: true, steamAccount: null });
    // Seed the mid-attempt residue SEPARATELY proven non-null below: a QR
    // matrix, a pending 2FA prompt and a stale error all landed DURING
    // this credentials attempt (e.g. a prior attempt's events / a failed
    // code submit). Success must CLEAR all three — asserting only that
    // they end null from an initially-null seed would pass even if the
    // success transition never touched them.
    await act(async () => {
      useAppStore.setState({
        qrMatrix: [[true, false], [false, true]],
        need2Fa: { kind: 'totp', prompt: 'Enter the code' },
        steamAuthError: 'stale mid-attempt error',
      });
    });
    expect(useAppStore.getState()).toMatchObject({
      qrMatrix: [[true, false], [false, true]],
      need2Fa: { kind: 'totp', prompt: 'Enter the code' },
      steamAuthError: 'stale mid-attempt error',
    });
    await act(async () => { approve('ian'); });
    expect(useAppStore.getState()).toMatchObject({ authModalOpen: false, steamAccount: 'ian', steamSigningIn: false, qrMatrix: null, need2Fa: null, steamAuthError: null });
    expect(screen.queryByRole('dialog')).toBeNull();
  });

  it('closes and shows the account after the phone approves', async () => {
    let approve: (account: string) => void = () => {};
    invokeMock.mockImplementationOnce(() => new Promise((resolve) => { approve = resolve; }));
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
    // Seed the mid-attempt residue (QR matrix, pending 2FA prompt, stale
    // error — proven non-null here) so QR-success must CLEAR all three,
    // exactly like the credentials leg; asserting only the end state from
    // an initially-null seed would pass if success never touched them.
    await act(async () => {
      useAppStore.setState({
        qrMatrix: [[true, false], [false, true]],
        need2Fa: { kind: 'totp', prompt: 'Enter the code' },
        steamAuthError: 'stale QR-attempt error',
      });
    });
    expect(useAppStore.getState()).toMatchObject({
      qrMatrix: [[true, false], [false, true]],
      need2Fa: { kind: 'totp', prompt: 'Enter the code' },
      steamAuthError: 'stale QR-attempt error',
    });
    await act(async () => { approve('ian'); });
    expect(useAppStore.getState()).toMatchObject({ authModalOpen: false, steamAccount: 'ian', steamSigningIn: false, qrMatrix: null, need2Fa: null, steamAuthError: null });
  });
});
