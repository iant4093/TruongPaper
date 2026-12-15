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
import { App } from '../src/App';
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
  // mockReset (not mockClear): also drops any queued mockImplementationOnce
  // / per-test implementation a previous test left unconsumed, so no
  // held-promise login stub can leak into the next test.
  invokeMock.mockReset();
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

  it('backdrop: mouseDown on the backdrop itself closes; on the panel or a bare click does not', async () => {
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    const dialog = screen.getByRole('dialog', { name: 'Sign in to Steam' });
    const backdrop = dialog.parentElement!;
    expect(backdrop.className).toContain('modal-backdrop');
    // Panel mousedown: target !== currentTarget (the panel is a child of
    // the backdrop), so the backdrop handler must not close.
    fireEvent.mouseDown(dialog);
    expect(useAppStore.getState().authModalOpen).toBe(true);
    // A click (not mousedown) on the backdrop: the handler is wired to
    // onMouseDown only (SteamAuthModal.tsx:163) — a bare click must not close.
    fireEvent.click(backdrop);
    expect(useAppStore.getState().authModalOpen).toBe(true);
    // Mousedown landing exactly on the backdrop closes.
    fireEvent.mouseDown(backdrop);
    expect(useAppStore.getState().authModalOpen).toBe(false);
  });

  it('tabsDisabled: steamSigningIn alone disables both tabs (startingAttempt not started)', async () => {
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    expect(screen.getByRole('button', { name: 'Steam app (QR)' })).toHaveProperty('disabled', false);
    expect(screen.getByRole('button', { name: 'Username and code' })).toHaveProperty('disabled', false);
    // Tab pressed state: the QR tab starts pressed (button-primary +
    // aria-pressed true), the password tab unpressed — and clicking the
    // password tab flips BOTH attributes, not just the rendered panel.
    const qrTab = screen.getByRole('button', { name: 'Steam app (QR)' });
    const pwTab = screen.getByRole('button', { name: 'Username and code' });
    expect(qrTab.getAttribute('aria-pressed')).toBe('true');
    expect(qrTab.className).toContain('button-primary');
    expect(pwTab.getAttribute('aria-pressed')).toBe('false');
    expect(pwTab.className).not.toContain('button-primary');
    await act(async () => { fireEvent.click(pwTab); });
    expect(pwTab.getAttribute('aria-pressed')).toBe('true');
    expect(pwTab.className).toContain('button-primary');
    expect(qrTab.getAttribute('aria-pressed')).toBe('false');
    expect(qrTab.className).not.toContain('button-primary');
    await act(async () => { fireEvent.click(qrTab); });
    expect(qrTab.getAttribute('aria-pressed')).toBe('true');
    expect(qrTab.className).toContain('button-primary');
    expect(pwTab.getAttribute('aria-pressed')).toBe('false');
    expect(pwTab.className).not.toContain('button-primary');
    // No attempt was started from this modal (startingAttempt=false), so
    // this pins the steamSigningIn half of tabsDisabled specifically — the
    // cancel-window test pins the startingAttempt half while signing-in
    // reads false. Deleting either operand fails one of the two.
    await act(async () => { useAppStore.setState({ steamSigningIn: true }); });
    expect(screen.getByRole('button', { name: 'Steam app (QR)' })).toHaveProperty('disabled', true);
    expect(screen.getByRole('button', { name: 'Username and code' })).toHaveProperty('disabled', true);
    await act(async () => { useAppStore.setState({ steamSigningIn: false }); });
    expect(screen.getByRole('button', { name: 'Steam app (QR)' })).toHaveProperty('disabled', false);
    expect(screen.getByRole('button', { name: 'Username and code' })).toHaveProperty('disabled', false);
  });

  it('QR focus: focused QR button unmounts mid-flight landing on the heading; the settle refocuses the remounted QR button FROM the heading', async () => {
    let rejectLogin!: (err: Error) => void;
    invokeMock.mockImplementationOnce(() => new Promise((_resolve, reject) => { rejectLogin = reject; }));
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    const qrButton = screen.getByRole('button', { name: 'Show QR code' });
    // Focus the QR button BEFORE submit (the keyboard path): its unmount
    // drops focus to <body>, and the heading fallback parks on the heading
    // whenever focus is stranded on <body> at signing-in start. The
    // had-focus ref is write-only now (set/cleared, never read as a gate);
    // the no-pre-focus mouse leg below pins the same park from <body>.
    await act(async () => { qrButton.focus(); });
    expect(document.activeElement).toBe(qrButton);
    await act(async () => { fireEvent.click(qrButton); });
    expect(useAppStore.getState().steamSigningIn).toBe(true);
    // Mid-flight: the focused button unmounted (generating message shown),
    // focus dropped to <body>, and the effect landed it on the heading.
    const heading = screen.getByRole('heading', { name: 'Sign in to Steam' });
    expect(screen.queryByRole('button', { name: 'Show QR code' })).toBeNull();
    expect(document.activeElement).toBe(heading);
    // Tabs stay disabled mid-flight via steamSigningIn (the startingAttempt
    // latch is cleared by the :104 effect once signing-in publishes).
    expect(screen.getByRole('button', { name: 'Steam app (QR)' })).toHaveProperty('disabled', true);
    expect(screen.getByRole('button', { name: 'Username and code' })).toHaveProperty('disabled', true);
    // Settle by rejection: the QR button remounts as "New QR code" and the
    // settle refocus (39-56) must fire FROM the heading (headingLanded)
    // to it — without the heading record, activeElement===heading is
    // neither <body> nor headingLanded and focus would stay stranded.
    await act(async () => { rejectLogin(new Error('QR session expired')); });
    await vi.waitFor(() => expect(document.activeElement).toBe(screen.getByRole('button', { name: 'New QR code' })));
    expect(screen.getByRole('button', { name: 'Steam app (QR)' })).toHaveProperty('disabled', false);
  });

  it('QR heading-park WITHOUT pre-focus: a mouse/WKWebView submit that never focuses the QR button still parks on the heading', async () => {
    // WKWebView mouse clicks do not focus buttons, so the flight starts
    // with focus stranded on <body> — the park must be unconditional on
    // that, not gated on a had-focus record (the focused leg above).
    let rejectLogin!: (err: Error) => void;
    invokeMock.mockImplementationOnce(() => new Promise((_resolve, reject) => { rejectLogin = reject; }));
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    // No qrButton.focus(): drop the modal's initial focus to <body> (the
    // WKWebView mouse state) and click — fireEvent.click does not focus.
    await act(async () => { (document.activeElement as HTMLElement | null)?.blur(); });
    expect(document.activeElement).toBe(document.body);
    const qrButton = screen.getByRole('button', { name: 'Show QR code' });
    await act(async () => { fireEvent.click(qrButton); });
    expect(useAppStore.getState().steamSigningIn).toBe(true);
    expect(document.activeElement).toBe(screen.getByRole('heading', { name: 'Sign in to Steam' }));
    // Settle from the heading park refocuses the remounted QR button.
    await act(async () => { rejectLogin(new Error('QR session expired')); });
    await vi.waitFor(() => expect(document.activeElement).toBe(screen.getByRole('button', { name: 'New QR code' })));
  });

  it('QR settle must NOT steal focus the user put on Close mid-flight (settle not-steal guard, QR path)', async () => {
    let rejectLogin!: (err: Error) => void;
    invokeMock.mockImplementationOnce(() => new Promise((_resolve, reject) => { rejectLogin = reject; }));
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    // Start the QR flight from the focused QR button (heading-parked
    // mid-flight, as in the settle-from-heading pin above)…
    const qrButton = screen.getByRole('button', { name: 'Show QR code' });
    await act(async () => { qrButton.focus(); });
    await act(async () => { fireEvent.click(qrButton); });
    expect(useAppStore.getState().steamSigningIn).toBe(true);
    expect(document.activeElement).toBe(screen.getByRole('heading', { name: 'Sign in to Steam' }));
    // …then deliberately move focus to Close mid-flight. The settle refocus
    // (SteamAuthModal.tsx:39-56) may fire only from <body>/the heading-park;
    // a deliberate placement on a real control must end the heading record
    // WITHOUT stealing focus back to the remounted QR button.
    const closeButton = screen.getByRole('button', { name: 'Close' });
    await act(async () => { closeButton.focus(); });
    expect(document.activeElement).toBe(closeButton);
    await act(async () => { rejectLogin(new Error('QR session expired')); });
    // Give the 0ms settle refocus timer its chance to (not) fire.
    await act(async () => { await new Promise((r) => setTimeout(r, 30)); });
    expect(screen.getByRole('button', { name: 'New QR code' })).toBeTruthy();
    expect(document.activeElement).toBe(closeButton);
  });

  it('password focus: focused password input is heading-parked at signing-in start; the settle refocuses the password input from the heading', async () => {
    let rejectCreds!: (err: Error) => void;
    let passwordEl: HTMLElement | null = null;
    invokeMock.mockImplementationOnce(() => {
      // jsdom does NOT drop focus when an input becomes disabled (a browser
      // does, to <body>, in the same commit that disables it). The store
      // publishes steamSigningIn=true BEFORE invoking, so blur here
      // simulates that browser drop at exactly the pre-commit moment; the
      // synthetic focus then re-records the pre-submit focus via the form's
      // onFocusCapture WITHOUT moving jsdom focus off <body> (the native
      // blur's handler ran with the pre-commit closure and cleared it).
      // At effect time the state matches a browser: record set, focus on
      // <body>, signing in — so the real heading fallback must fire.
      (document.activeElement as HTMLElement | null)?.blur();
      if (passwordEl) fireEvent.focus(passwordEl);
      return new Promise((_resolve, reject) => { rejectCreds = reject; });
    });
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    fireEvent.click(screen.getByText('Username and code'));
    fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
    fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
    const passwordInput = screen.getByPlaceholderText('Steam Password');
    // The password field must be a real password input (masked), not text.
    expect((passwordInput as HTMLInputElement).type).toBe('password');
    passwordEl = passwordInput as HTMLElement;
    // Focus password pre-submit (keyboard path): disabling drops focus to
    // <body>, and the heading fallback parks whenever focus is on <body>
    // at signing-in start — passwordHadFocusRef is write-only and does
    // not gate it (the no-pre-focus mouse leg below proves the same park).
    await act(async () => { passwordInput.focus(); });
    expect(document.activeElement).toBe(passwordInput);
    await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
    expect(useAppStore.getState().steamSigningIn).toBe(true);
    // Mid-flight: inputs disabled, focus dropped to <body> at start and
    // parked on the heading for the whole flight (not only at settle).
    const heading = screen.getByRole('heading', { name: 'Sign in to Steam' });
    expect((screen.getByPlaceholderText('Steam Password') as HTMLInputElement).disabled).toBe(true);
    expect(document.activeElement).toBe(heading);
    // Settle by rejection: settle refocus (:39-56, headingLanded path)
    // hands focus back to the password input — disabled-fallback to the
    // heading would show here if this only fired from <body>.
    await act(async () => { rejectCreds(new Error('bad password')); });
    await vi.waitFor(() => expect(document.activeElement).toBe(screen.getByPlaceholderText('Steam Password')));
    expect((screen.getByPlaceholderText('Steam Password') as HTMLInputElement).disabled).toBe(false);
  });

  it('password heading-park WITHOUT pre-focus: autofilled credentials + mouse submit (no focused control) still parks on the heading', async () => {
    // WKWebView mouse submit never focuses a form control (and autofill
    // leaves focus on <body>): the park must fire from <body> alone, with
    // no password focus and no synthetic blur/re-record replay.
    let rejectCreds!: (err: Error) => void;
    invokeMock.mockImplementationOnce(() => new Promise((_resolve, reject) => { rejectCreds = reject; }));
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    fireEvent.click(screen.getByText('Username and code'));
    fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
    fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
    await act(async () => { (document.activeElement as HTMLElement | null)?.blur(); });
    expect(document.activeElement).toBe(document.body);
    await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
    expect(useAppStore.getState().steamSigningIn).toBe(true);
    expect((screen.getByPlaceholderText('Steam Password') as HTMLInputElement).disabled).toBe(true);
    expect(document.activeElement).toBe(screen.getByRole('heading', { name: 'Sign in to Steam' }));
    await act(async () => { rejectCreds(new Error('bad password')); });
    await vi.waitFor(() => expect(document.activeElement).toBe(screen.getByPlaceholderText('Steam Password')));
  });

  it('password settle must NOT steal focus the user put on Close mid-flight (settle not-steal guard, password path)', async () => {
    let rejectCreds!: (err: Error) => void;
    let passwordEl: HTMLElement | null = null;
    invokeMock.mockImplementationOnce(() => {
      // Same pre-commit blur/re-record the heading-park pin uses, to land
      // the flight heading-parked exactly like a browser.
      (document.activeElement as HTMLElement | null)?.blur();
      if (passwordEl) fireEvent.focus(passwordEl);
      return new Promise((_resolve, reject) => { rejectCreds = reject; });
    });
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    fireEvent.click(screen.getByText('Username and code'));
    fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
    fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
    const passwordInput = screen.getByPlaceholderText('Steam Password');
    passwordEl = passwordInput as HTMLElement;
    await act(async () => { passwordInput.focus(); });
    await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
    expect(useAppStore.getState().steamSigningIn).toBe(true);
    expect(document.activeElement).toBe(screen.getByRole('heading', { name: 'Sign in to Steam' }));
    // Deliberate mid-flight focus move to Close: the settle refocus must
    // not steal it back to the password input (the heading record ends).
    const closeButton = screen.getByRole('button', { name: 'Close' });
    await act(async () => { closeButton.focus(); });
    expect(document.activeElement).toBe(closeButton);
    await act(async () => { rejectCreds(new Error('bad password')); });
    await act(async () => { await new Promise((r) => setTimeout(r, 30)); });
    expect(useAppStore.getState().steamSigningIn).toBe(false);
    expect(document.activeElement).toBe(closeButton);
    expect(document.activeElement).not.toBe(screen.getByPlaceholderText('Steam Password'));
  });

  it('password post-commit disable-blur leg: focus stranded on <body> at signing-in start parks on the heading (unconditional park; the had-focus ref is write-only)', async () => {
    // Actual production semantics (SteamAuthModal.tsx password effect):
    // the heading park fires whenever focus is on <body> at signing-in
    // start — passwordHadFocusRef is WRITE-ONLY (the focus/blur captures
    // set/clear it, nothing reads it as a gate), so the onBlurCapture
    // `if (steamSigningIn) return` guard has no observable effect on the
    // park: with or without the record, a post-commit disable-blur to
    // <body> parks on the heading. This leg pins that observable (park
    // from <body> after a genuine post-commit blur closure) rather than
    // claiming the guard isolates anything. It runs the REAL sequence:
    // submit commits with the inputs disabled (store publishes
    // steamSigningIn first), jsdom keeps focus on the disabled password
    // input, and only THEN is the disable-blur replayed — so the blur
    // handler's closure genuinely carries steamSigningIn=true.
    let rejectCreds!: (err: Error) => void;
    invokeMock.mockImplementationOnce(() => new Promise((_resolve, reject) => { rejectCreds = reject; }));
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    fireEvent.click(screen.getByText('Username and code'));
    fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
    fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
    const passwordInput = screen.getByPlaceholderText('Steam Password');
    await act(async () => { passwordInput.focus(); });
    expect(document.activeElement).toBe(passwordInput);
    await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
    // Post-commit state (the real disable moment): signing in, input
    // disabled, focus STILL on it in jsdom (a browser would drop it to
    // <body> — replayed next; the heading effect could not fire yet:
    // activeElement was never <body>).
    expect(useAppStore.getState().steamSigningIn).toBe(true);
    expect((passwordInput as HTMLInputElement).disabled).toBe(true);
    expect(document.activeElement).toBe(passwordInput);
    // The genuine disable-blur: focus drops to <body> AFTER the commit,
    // relatedTarget null. The blur capture runs with steamSigningIn=true
    // (its guard returns early) — but since the record is write-only, the
    // observable pinned here is simply: focus on <body> at signing-in
    // start parks on the heading, record or no record.
    // jsdom's blur() on a DISABLED element is a no-op (as pinned in
    // localImport.test.tsx), so replay the drop faithfully: a
    // null-relatedTarget focusOut on the password input (what a browser
    // fires when the focused control is disabled) plus the focus landing
    // on <body> itself.
    document.body.tabIndex = -1;
    try {
      await act(async () => {
        fireEvent.focusOut(passwordInput, { relatedTarget: null });
        document.body.focus();
      });
      expect(document.activeElement).toBe(document.body);
    // Re-run the heading-fallback effect (its steamSigningIn dep): in a
    // browser the effect itself runs at the disable commit, AFTER the
    // browser's own focus drop, so it sees <body> immediately; jsdom
    // needs this dep toggle to replay that effect moment at the same
    // state (signing-in, focus on <body>). The unconditional park must
    // land focus on the heading. (This does not isolate the write-only
    // record: a cleared record parks identically — that unconditional
    // <body> gate is exactly the production semantics being pinned.)
    await act(async () => { useAppStore.setState({ steamSigningIn: false }); });
    await act(async () => { useAppStore.setState({ steamSigningIn: true }); });
    expect(document.activeElement).toBe(screen.getByRole('heading', { name: 'Sign in to Steam' }));
    // Settle: the intact heading record hands focus back to the password
    // input from the heading (not merely from <body>).
    await act(async () => { rejectCreds(new Error('bad password')); });
    await vi.waitFor(() => expect(document.activeElement).toBe(screen.getByPlaceholderText('Steam Password')));
    } finally {
      document.body.removeAttribute('tabindex');
    }
  });

  it('2FA focus: a failed verify settling with focus on <body> refocuses the code input; settling with focus on a real control does not steal it', async () => {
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
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'Enter the code' } } as never);
      });
      const codeInput = screen.getByPlaceholderText('Authenticator 2FA Code');
      fireEvent.change(codeInput, { target: { value: 'WRONG1' } });
      // Focus the code input as a typing user would (fireEvent.click does
      // not move focus in jsdom, and the :303 guard keys off <body>).
      await act(async () => { codeInput.focus(); });
      expect(document.activeElement).toBe(codeInput);
      let rejectSubmit!: (err: Error) => void;
      invokeMock.mockImplementationOnce(() => new Promise((_resolve, reject) => { rejectSubmit = reject; }));
      await act(async () => { fireEvent.click(screen.getByText('Verify code')); });
      expect(screen.getByRole('button', { name: 'Verifying…' })).toBeTruthy();
      // Focus stranded on <body> before the settle (the :297-305 refocus
      // fires only from <body>): the failed verify must land focus back
      // on the code input and release verifying.
      await act(async () => { (document.activeElement as HTMLElement | null)?.blur(); });
      expect(document.activeElement).toBe(document.body);
      await act(async () => { rejectSubmit(new Error('Incorrect code')); });
      await vi.waitFor(() => expect(document.activeElement).toBe(screen.getByPlaceholderText('Authenticator 2FA Code')));
      expect(screen.getByRole('button', { name: 'Verify code' })).toBeTruthy();
      // Second failed verify, but this time the user has deliberately put
      // focus on the Close button before settle: the refocus must NOT
      // steal it (guard `activeElement !== body` at :303).
      fireEvent.change(screen.getByPlaceholderText('Authenticator 2FA Code'), { target: { value: 'WRONG2' } });
      let rejectSubmit2!: (err: Error) => void;
      invokeMock.mockImplementationOnce(() => new Promise((_resolve, reject) => { rejectSubmit2 = reject; }));
      await act(async () => { fireEvent.click(screen.getByText('Verify code')); });
      const closeButton = screen.getByRole('button', { name: 'Close' });
      await act(async () => { closeButton.focus(); });
      expect(document.activeElement).toBe(closeButton);
      await act(async () => { rejectSubmit2(new Error('Incorrect code again')); });
      // Give the 0ms settle refocus timer its chance to (not) fire.
      await act(async () => { await new Promise((r) => setTimeout(r, 30)); });
      expect(document.activeElement).toBe(closeButton);
      expect(screen.getByRole('button', { name: 'Verify code' })).toBeTruthy();
    } finally {
      unlisten();
    }
  });

  it('round-54 #94: need2Fa ARRIVAL focus — heading-parked arrival lands focus in the code field; Close-focused arrival is NOT stolen; a REPLACEMENT prompt keeps focus in the code field and clears the typed code', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true });
        render(<SteamAuthModal />);
      });
      fireEvent.click(screen.getByText('Username and code'));
      fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
      const passwordInput = screen.getByPlaceholderText('Steam Password') as HTMLInputElement;
      fireEvent.change(passwordInput, { target: { value: 'pw' } });
      // Leg 1 — HEADING-PARKED arrival (the real submit flow): Sign In
      // parks focus on the heading (fields disable under the flight);
      // when the prompt lands the arrival effect must move focus from
      // the heading park into the code field explicitly (mount
      // autoFocus cannot fire on the reused form node). The park is
      // landed exactly like the heading-park pin below: the browser's
      // disable-drop is replayed inside the invoke, pre-commit.
      let passwordEl: HTMLElement | null = passwordInput;
      invokeMock.mockImplementationOnce(() => {
        (document.activeElement as HTMLElement | null)?.blur();
        if (passwordEl) fireEvent.focus(passwordEl);
        return new Promise(() => {}); // credentials login stays pending
      });
      await act(async () => { passwordInput.focus(); });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      const heading = screen.getByRole('heading', { name: 'Sign in to Steam' });
      await vi.waitFor(() => expect(document.activeElement).toBe(heading));
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'Enter the code' } } as never);
      });
      const codeInput = screen.getByPlaceholderText('Authenticator 2FA Code') as HTMLInputElement;
      expect(document.activeElement).toBe(codeInput);
      // Leg 2 — CLOSE-focused REPLACEMENT arrival: a deliberate focus on a
      // real control must not be stolen when the next prompt lands.
      const closeButton = screen.getByRole('button', { name: 'Close' });
      await act(async () => { closeButton.focus(); });
      expect(document.activeElement).toBe(closeButton);
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'Enter a fresh code' } } as never);
      });
      expect(useAppStore.getState().need2Fa).toMatchObject({ prompt: 'Enter a fresh code' });
      expect(document.activeElement).toBe(closeButton); // not stolen
      // Leg 3 — REPLACEMENT prompt while typing in the code field: focus
      // stays in the field and the previously typed code is cleared (the
      // backend already consumed the submitted code for the old prompt).
      await act(async () => { codeInput.focus(); });
      fireEvent.change(codeInput, { target: { value: 'STALE1' } });
      expect(codeInput.value).toBe('STALE1');
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'email', prompt: 'Check your email' } } as never);
      });
      const emailCode = screen.getByPlaceholderText('Email Steam Guard Code') as HTMLInputElement;
      expect(document.activeElement).toBe(emailCode);
      expect(emailCode.value).toBe('');
    } finally {
      unlisten();
    }
  });

  it('verify-success ACK from the heading park: focus re-parks on the heading (not <body>) and the acked code is cleared for a later prompt', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true });
        render(<SteamAuthModal />);
      });
      fireEvent.click(screen.getByText('Username and code'));
      fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
      const passwordInput = screen.getByPlaceholderText('Steam Password') as HTMLInputElement;
      let passwordEl: HTMLElement | null = passwordInput;
      // Land heading-parked at credentials submit exactly like the password
      // heading-park pin (browser disable-drop replayed pre-commit).
      invokeMock.mockImplementationOnce(() => {
        (document.activeElement as HTMLElement | null)?.blur();
        if (passwordEl) fireEvent.focus(passwordEl);
        return new Promise(() => {}); // credentials login stays pending
      });
      await act(async () => { passwordInput.focus(); });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      const heading = screen.getByRole('heading', { name: 'Sign in to Steam' });
      expect(document.activeElement).toBe(heading);
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'Enter the code' } } as never);
      });
      fireEvent.change(screen.getByPlaceholderText('Authenticator 2FA Code'), { target: { value: 'AB12C' } });
      // Genuine typing-user flow: focus the CODE input (not a manual
      // heading pre-focus). The ack clears need2Fa and swaps back to the
      // (disabled, still-signing-in) password form; a browser drops the
      // reused node's focus to <body> at that disable, and the ack effect
      // / settle timer re-park on the heading. jsdom instead keeps focus
      // on the reused node even once disabled, and blur() on a disabled
      // input is a no-op — so the submit stub replays the browser drop
      // pre-commit (input still enabled), exactly like the password-park
      // pin's blur replay.
      const codeInput = screen.getByPlaceholderText('Authenticator 2FA Code');
      await act(async () => { codeInput.focus(); });
      expect(document.activeElement).toBe(codeInput);
      invokeMock.mockImplementationOnce(async () => {
        (document.activeElement as HTMLElement | null)?.blur();
        return null;
      });
      await act(async () => { fireEvent.click(screen.getByText('Verify code')); });
      expect(invokeMock).toHaveBeenCalledWith('steam_submit_2fa_code', { code: 'AB12C' });
      expect(useAppStore.getState().need2Fa).toBeNull();
      await vi.waitFor(() => expect(document.activeElement).toBe(heading));
      expect(document.activeElement).not.toBe(document.body);
      // Acked code cleared: a later prompt starts empty.
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'Enter a fresh code' } } as never);
      });
      expect((screen.getByPlaceholderText('Authenticator 2FA Code') as HTMLInputElement).value).toBe('');
    } finally {
      unlisten();
    }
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

  it('round-45 #94: QR all-light matrix — blank payload shows the retry button (no canvas, no "QR code ready"), and retry starts a session', async () => {
    await act(async () => {
      useAppStore.setState({ authModalOpen: true, qrMatrix: [[false, false], [false, false]] });
      render(<SteamAuthModal />);
    });
    // All-light is NOT usable: no canvas painted, no ready announcement.
    expect(document.querySelector('canvas')).toBeNull();
    expect(screen.queryByText('QR code ready')).toBeNull();
    expect(ctx.rects).toEqual([]);
    const retry = screen.getByRole('button', { name: /QR code/ });
    await act(async () => { fireEvent.click(retry); });
    expect(invokeMock).toHaveBeenCalledWith('steam_login_qr', undefined);
  });

  it('round-49 #95: QR DRAW-FAILURE legs — null 2d context and throwing draw each flip to the retry button (never a blank canvas posing as ready); a fresh usable matrix after heal redraws; retry click starts a session', async () => {
    const usableMatrix = [[true, false], [false, true]];
    // Phase A — getContext returns NULL: retry state, no ready text.
    vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(() => null as never);
    await act(async () => {
      useAppStore.setState({ authModalOpen: true, qrMatrix: usableMatrix as never });
      render(<SteamAuthModal />);
    });
    expect(document.querySelector('canvas'), 'null ctx').toBeNull();
    expect(screen.queryByText('QR code ready'), 'null ctx').toBeNull();
    expect(screen.getByRole('button', { name: /QR code/ }), 'null ctx retry offered').toBeTruthy();
    expect(ctx.rects, 'null ctx drew nothing').toEqual([]);
    cleanup();
    // Phase B — getContext THROWS: same retry state, no escape.
    vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(() => { throw new Error('getContext exploded49'); });
    await act(async () => {
      useAppStore.setState({ authModalOpen: true, qrMatrix: usableMatrix as never });
      render(<SteamAuthModal />);
    });
    expect(document.querySelector('canvas'), 'throwing ctx').toBeNull();
    expect(screen.getByRole('button', { name: /QR code/ }), 'throwing ctx retry offered').toBeTruthy();
    cleanup();
    // Phase C — context DRAW throws (fillRect): retry state.
    vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(
      () => ({ fillStyle: '', fillRect: () => { throw new Error('fillRect exploded49'); } }) as never,
    );
    await act(async () => {
      useAppStore.setState({ authModalOpen: true, qrMatrix: usableMatrix as never });
      render(<SteamAuthModal />);
    });
    expect(document.querySelector('canvas'), 'throwing fillRect').toBeNull();
    expect(screen.queryByText('QR code ready'), 'throwing fillRect').toBeNull();
    expect(screen.getByRole('button', { name: /QR code/ }), 'throwing fillRect retry offered').toBeTruthy();
    // Retry click starts a fresh QR session from the failure state.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /QR code/ })); });
    expect(invokeMock).toHaveBeenCalledWith('steam_login_qr', undefined);
    cleanup();
    // Phase D — heal: a NEW usable matrix resets the draw-failure state
    // and redraws for real (canvas + ready, rects painted).
    vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(
      () => ctx as unknown as CanvasRenderingContext2D,
    );
    ctx.rects.length = 0;
    await act(async () => {
      useAppStore.setState({ authModalOpen: true, qrMatrix: [[false, true], [true, false]] as never });
      render(<SteamAuthModal />);
    });
    expect(document.querySelector('canvas'), 'healed redraw').toBeTruthy();
    expect(screen.getByText('QR code ready'), 'healed redraw').toBeTruthy();
    expect(ctx.rects.length).toBeGreaterThan(0);
  });

  it('round-45 #95: usableQrMatrix corrupt shapes — non-array/empty/empty-row/corrupt-row/all-light/single-light/throwing-cell all render the retry state, never a canvas', async () => {
    const throwingCellRow: unknown[] = [true];
    Object.defineProperty(throwingCellRow, '0', {
      configurable: true,
      enumerable: true,
      get() { throw new Error('cell getter exploded45'); },
    });
    const corruptShapes: Array<{ label: string; matrix: unknown }> = [
      { label: 'non-array matrix', matrix: 'nope' },
      { label: 'empty matrix', matrix: [] },
      { label: 'empty row', matrix: [[]] },
      { label: 'corrupt second row', matrix: [[true], 'not-a-row'] },
      { label: 'all-light', matrix: [[false, false]] },
      { label: 'single light cell', matrix: [[false]] },
      { label: 'throwing cell getter', matrix: [throwingCellRow] },
      { label: 'null matrix', matrix: null },
    ];
    for (const { label, matrix } of corruptShapes) {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true, qrMatrix: matrix as never });
        render(<SteamAuthModal />);
      });
      expect(document.querySelector('canvas'), label).toBeNull();
      expect(screen.queryByText('QR code ready'), label).toBeNull();
      expect(screen.getByRole('button', { name: /QR code/ }), label).toBeTruthy();
      cleanup();
    }
    expect(ctx.rects).toEqual([]);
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
      // Replay the real moment: the submit disabled the form, which dropped
      // focus to <body> in a browser (jsdom keeps it on the tab), and the
      // prompt arrives AFTER that drop.
      document.body.tabIndex = -1;
      try {
        await act(async () => { document.body.focus(); });
        expect(document.activeElement).toBe(document.body);
        await act(async () => {
          listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'email', prompt: 'Check your email' } } as never);
        });
      } finally {
        document.body.removeAttribute('tabindex');
      }
      expect(screen.getByText('Check your email')).toBeTruthy();
      // Prompt arrival focuses the code input when focus is stranded
      // (production effect on need2Fa: <body>/heading/token fields →
      // code input) — React's mount-only autoFocus alone would miss the
      // password->2FA DOM-node reuse, so the effect does it explicitly.
      // The not-steal counterpart (Close focused → arrival stays) is
      // pinned in the dedicated arrival leg below.
      expect(document.activeElement).toBe(screen.getByPlaceholderText('Email Steam Guard Code'));
      fireEvent.change(screen.getByPlaceholderText('Email Steam Guard Code'), { target: { value: 'AB12C' } });
      await act(async () => {
        fireEvent.click(screen.getByText('Verify code'));
      });
      expect(invokeMock).toHaveBeenCalledWith('steam_submit_2fa_code', { code: 'AB12C' });
      expect(useAppStore.getState().need2Fa).toBeNull();
      expect(screen.queryByText('Check your email')).toBeNull();
      // The acked code is cleared (not retained in local state): a LATER
      // prompt mounts its code field empty, never pre-filled with AB12C.
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'email', prompt: 'Check your email again' } } as never);
      });
      expect((screen.getByPlaceholderText('Email Steam Guard Code') as HTMLInputElement).value).toBe('');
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

  it('2FA prompt arrival does NOT steal focus from Close (a deliberately focused real control stays)', async () => {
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
      // Deliberate mid-flight placement on Close before the prompt lands:
      // the arrival effect may focus the code input only from stranded
      // focus (<body>/heading/token), never stealing a real control.
      const closeButton = screen.getByRole('button', { name: 'Close' });
      await act(async () => { closeButton.focus(); });
      expect(document.activeElement).toBe(closeButton);
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'Enter the code' } } as never);
      });
      expect(screen.getByText('Enter the code')).toBeTruthy();
      expect(document.activeElement).toBe(closeButton);
      expect(document.activeElement).not.toBe(screen.getByPlaceholderText('Authenticator 2FA Code'));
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

  it('round-38 #18: reopen via the REAL App boundary key rotation (steam:open/closed) — not a manual remount, not a copied harness key', async () => {
    // App.tsx mounts the steam modal as
    //   <ModalErrorBoundary key={`steam:${steamModalOpen ? 'open' : 'closed'}`}>
    //     {authOpen && <SteamAuthModal/>}
    // (steamModalOpen = the useAppStore authModalOpen selector) so EVERY
    // open/close toggle rotates the boundary key and remounts the modal
    // subtree fresh. Drive the REAL <App/> (not a harness copying the key
    // expression): a hardcoded-key harness passes even if App's own key
    // expression or its authModalOpen selector breaks, keeping the old
    // modal instance — and its local tab state — alive across reopen.
    // App's mount effect runs initAppListeners -> refreshAll, so serve the
    // same canned refresh data initStoreListeners uses.
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_get_status') return { filterMode: 'all', featuredOnly: false, unusedQueue: [], favoritePhotos: [], currentPhotoByMonitor: {}, cachedBytes: 0, maxCacheBytes: 1, historyCount: 0, blacklistCount: 0, isRefilling: false, rateLimitRemaining: 100 };
      if (cmd === 'monitors_list') return [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } }];
      if (cmd === 'library_list_wallpapers' || cmd === 'playlist_list' || cmd === 'photo_list_albums') return [];
      if (cmd === 'settings_get') return {};
      if (cmd === 'steam_account') return null;
      if (cmd === 'wallpaper_list_presets') return {};
      return defaultInvoke(cmd);
    });
    await act(async () => {
      useAppStore.setState({
        authModalOpen: true,
        qrMatrix: [[true]],
        need2Fa: { kind: 'email', prompt: 'Check your email' },
      });
      render(<App />);
    });
    // The lazy modal chunk loads inside App's Suspense: await the dialog
    // (the modal-open selector drove authOpen -> mount under the boundary).
    expect(await screen.findByRole('dialog', { name: 'Sign in to Steam' })).toBeTruthy();
    fireEvent.click(screen.getByText('Username and code'));
    expect(screen.getByText('Check your email')).toBeTruthy(); // local tab = credentials, prompt showing
    // Close through the modal itself: authModalOpen flips false → the
    // boundary key rotates to steam:closed → subtree remounts empty.
    fireEvent.click(screen.getByText('Close'));
    expect(useAppStore.getState().authModalOpen).toBe(false);
    expect(screen.queryByRole('dialog', { name: 'Sign in to Steam' })).toBeNull();
    // Reopen through the store only (no manual unmount/render): the key
    // rotates back to steam:open, remounting FRESH local state — default
    // QR tab, no stale 2FA prompt carried over.
    await act(async () => { useAppStore.setState({ authModalOpen: true }); });
    expect(screen.getByRole('dialog', { name: 'Sign in to Steam' })).toBeTruthy();
    expect(screen.queryByText('Check your email')).toBeNull();
    expect(screen.getByRole('button', { name: 'Show QR code' })).toBeTruthy();
    expect(screen.queryByPlaceholderText('Steam Username')).toBeNull();
    fireEvent.click(screen.getByText('Username and code'));
    expect(screen.getByPlaceholderText('Steam Username')).toBeTruthy();
    expect(screen.queryByText('Check your email')).toBeNull();
  });

  it('round-39 #17: boundary-key UNIQUE role — a latched ModalErrorBoundary error survives fixing the thrower, but close+reopen via App authModalOpen rotates the key and resets it (lazy chunk pre-resolved, so the nonce alone cannot explain the reset)', async () => {
    // Pre-resolve the lazy chunk: the SteamAuthModal module is already
    // loaded, so every later open's fresh lazy component (nonce bump)
    // resolves instantly from the module registry. That isolates the
    // BOUNDARY KEY's role: a fresh lazy identity alone cannot clear a
    // latched boundary (its render() returns the fallback without ever
    // rendering children) — only the key rotation on close/open can.
    await expect(import('../src/components/SteamAuthModal')).resolves.toBeTruthy();
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_get_status') return { filterMode: 'all', featuredOnly: false, unusedQueue: [], favoritePhotos: [], currentPhotoByMonitor: {}, cachedBytes: 0, maxCacheBytes: 1, historyCount: 0, blacklistCount: 0, isRefilling: false, rateLimitRemaining: 100 };
      if (cmd === 'monitors_list') return [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } }];
      if (cmd === 'library_list_wallpapers' || cmd === 'playlist_list' || cmd === 'photo_list_albums') return [];
      if (cmd === 'settings_get') return {};
      if (cmd === 'steam_account') return null;
      if (cmd === 'wallpaper_list_presets') return {};
      return defaultInvoke(cmd);
    });
    // Silence React's error logging for the intentional throw (and keep
    // the spy scoped to this test via the finally restore below).
    const consoleSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    // Stub the boundary onError CLEANUP (closeSteamAuthModal) to a no-op
    // for this leg: otherwise reportModalError auto-closes the modal,
    // rotating the key immediately and masking the latch. With cleanup
    // suppressed, authModalOpen stays true and the steam:open boundary
    // stays LATCHED on its fallback — the state the key rotation resets.
    const realClose = useAppStore.getState().closeSteamAuthModal;
    try {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true, closeSteamAuthModal: () => {} });
        render(<App />);
      });
      expect(await screen.findByRole('dialog', { name: 'Sign in to Steam' })).toBeTruthy();
      // Move to the password tab (the throwing read lives in that branch).
      fireEvent.click(screen.getByText('Username and code'));
      expect(screen.getByPlaceholderText('Steam Username')).toBeTruthy();
      // INJECT the modal render error: a need2Fa whose `prompt` getter
      // throws when the password branch reads it. The boundary catches,
      // latches its fallback, and (cleanup suppressed) authModalOpen
      // stays true under the same steam:open key.
      await act(async () => {
        useAppStore.setState({
          need2Fa: {
            kind: 'email',
            get prompt(): string { throw new Error('boundary-key injected modal failure'); },
          } as never,
        });
      });
      expect(await screen.findByText(/That dialog could not be loaded: boundary-key injected modal failure/)).toBeTruthy();
      expect(screen.queryByRole('dialog', { name: 'Sign in to Steam' })).toBeNull();
      expect(useAppStore.getState().authModalOpen).toBe(true); // latch held open by the suppressed cleanup
      // FIX the thrower: the fallback must STILL be latched — a boundary
      // in its error state never re-renders children, so neither the
      // fixed store nor the (pre-resolved) lazy can clear it under the
      // same key.
      await act(async () => { useAppStore.setState({ need2Fa: null }); });
      expect(screen.getByText(/That dialog could not be loaded: boundary-key injected modal failure/)).toBeTruthy();
      expect(screen.queryByRole('dialog', { name: 'Sign in to Steam' })).toBeNull();
      // CLOSE + REOPEN via authModalOpen (the real App wiring): the key
      // rotates steam:open → steam:closed → steam:open, REMOUNTING the
      // boundary with a fresh (null) error. The modal renders clean.
      await act(async () => { useAppStore.setState({ authModalOpen: false }); });
      await act(async () => { useAppStore.setState({ authModalOpen: true }); });
      expect(await screen.findByRole('dialog', { name: 'Sign in to Steam' })).toBeTruthy();
      expect(screen.queryByText(/That dialog could not be loaded/)).toBeNull();
    } finally {
      consoleSpy.mockRestore();
      useAppStore.setState({ closeSteamAuthModal: realClose });
    }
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
      const oldCodeInput = screen.getByPlaceholderText('Authenticator 2FA Code') as HTMLInputElement;
      expect(oldCodeInput.readOnly).toBe(false);
      expect(oldCodeInput.getAttribute('aria-busy')).toBe('false');
      await act(async () => { fireEvent.click(screen.getByText('Verify code')); });
      expect((screen.getByRole('button', { name: 'Verifying…' }) as HTMLButtonElement).disabled).toBe(true);
      // While verifying, the code field is readOnly + aria-busy…
      expect(oldCodeInput.readOnly).toBe(true);
      expect(oldCodeInput.getAttribute('aria-busy')).toBe('true');
      // …and a second submit while pending is a no-op (the onSubmit
      // `if (verifying) return` guard): replay a form submit (what Enter in
      // the field fires) and prove no second backend call is made.
      const submitCallsBefore = invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_submit_2fa_code').length;
      expect(submitCallsBefore).toBe(1);
      await act(async () => { fireEvent.submit(oldCodeInput.closest('form')!); });
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_submit_2fa_code')).toHaveLength(submitCallsBefore);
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

  it('credentials path: during the cancel window the form is disabled and attempt 2 proceeds with its captured credentials when the cancel settles', async () => {
    // Round-40: inputs + submit are disabled while startingAttempt (the
    // cancel-await window), so attempt 2 cannot be superseded from the
    // form mid-window; it publishes and invokes with the pw2 captured at
    // its submit once the cancel settles.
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
      // During the cancel-await window the form is disabled (round-40):
      // editing/submitting cannot supersede attempt 2 from the form.
      expect(screen.getByPlaceholderText('Steam Username')).toHaveProperty('disabled', true);
      expect(screen.getByPlaceholderText('Steam Password')).toHaveProperty('disabled', true);
      expect(screen.getByText('Sign In')).toHaveProperty('disabled', true);
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw3' } });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      expect(useAppStore.getState().steamLoginAttempt).toBe(attempt2Token);
      expect(useAppStore.getState().steamSigningIn).toBe(false);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_login_credentials')).toHaveLength(1);
      // The cancel settles: attempt 2 publishes and invokes with the pw2
      // captured at its submit (not the later-typed pw3).
      await act(async () => { releaseCancel(); });
      await vi.waitFor(() => expect(useAppStore.getState().steamSigningIn).toBe(true));
      const credentialPasswords = invokeMock.mock.calls
        .filter(([cmd]) => cmd === 'steam_login_credentials')
        .map(([, args]) => (args as { password?: string }).password);
      expect(credentialPasswords).toEqual(['pw', 'pw2']);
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
    // The form is usable again (password cleared, Sign In enabled) — and
    // ONLY the password is cleared: the typed username is retained for the
    // retry (a failed sign-in must not make the user retype it).
    expect((screen.getByPlaceholderText('Steam Password') as HTMLInputElement).value).toBe('');
    expect((screen.getByPlaceholderText('Steam Username') as HTMLInputElement).value).toBe('ian');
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

  // ---- Round-24 #91 legs ----
  it('switch-tab-after-error: a password failure error is gone after switching to the QR tab', async () => {
    invokeMock.mockImplementationOnce(async () => { throw new Error('bad password'); });
    await act(async () => { useAppStore.setState({ authModalOpen: true }); render(<SteamAuthModal />); });
    fireEvent.click(screen.getByText('Username and code'));
    fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
    fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'wrong' } });
    await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
    expect(await screen.findByRole('alert', {}, { timeout: 5000 })).toBeTruthy();
    expect(screen.getByRole('alert').textContent).toContain('bad password');
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Steam app (QR)' })); });
    expect(useAppStore.getState().steamAuthError).toBeNull();
    expect(screen.queryByRole('alert')).toBeNull();
  });

  it('round-27 #23 same-tab re-click: clicking the ACTIVE password tab keeps its error (round-26 guard)', async () => {
    invokeMock.mockImplementationOnce(async () => { throw new Error('bad password'); });
    await act(async () => { useAppStore.setState({ authModalOpen: true }); render(<SteamAuthModal />); });
    fireEvent.click(screen.getByText('Username and code'));
    fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
    fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'wrong' } });
    await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
    expect(await screen.findByRole('alert', {}, { timeout: 5000 })).toBeTruthy();
    expect(screen.getByRole('alert').textContent).toContain('bad password');
    // Re-click the ACTIVE tab: only an actual tab CHANGE clears the shared
    // error — the guard (next === tab → return) must leave this tab's own
    // error standing. Deleting the guard clears it here.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Username and code' })); });
    expect(useAppStore.getState().steamAuthError).toBe('bad password');
    expect(screen.getByRole('alert').textContent).toContain('bad password');
    // Still on the password tab (fields intact), so the error stays scoped here.
    expect((screen.getByPlaceholderText('Steam Username') as HTMLInputElement).value).toBe('ian');
  });

  it('round-27 #23 twin: clicking the ACTIVE QR tab keeps its error', async () => {
    invokeMock.mockImplementationOnce(async () => { throw new Error('QR session expired'); });
    await act(async () => { useAppStore.setState({ authModalOpen: true }); render(<SteamAuthModal />); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
    expect(await screen.findByRole('alert', {}, { timeout: 5000 })).toBeTruthy();
    expect(screen.getByRole('alert').textContent).toContain('QR session expired');
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Steam app (QR)' })); });
    expect(useAppStore.getState().steamAuthError).toBe('QR session expired');
    expect(screen.getByRole('alert').textContent).toContain('QR session expired');
  });

  it('switch-tab-after-error: a QR failure error is gone after switching to the password tab', async () => {
    invokeMock.mockImplementationOnce(async () => { throw new Error('QR session expired'); });
    await act(async () => { useAppStore.setState({ authModalOpen: true }); render(<SteamAuthModal />); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
    expect(await screen.findByRole('alert', {}, { timeout: 5000 })).toBeTruthy();
    expect(screen.getByRole('alert').textContent).toContain('QR session expired');
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Username and code' })); });
    expect(useAppStore.getState().steamAuthError).toBeNull();
    expect(screen.queryByRole('alert')).toBeNull();
    expect(screen.getByPlaceholderText('Steam Username')).toBeTruthy();
  });

  it('QR label: a password failure settling on the password tab does NOT flip the QR button to "New QR code"', async () => {
    invokeMock.mockImplementationOnce(async () => { throw new Error('bad password'); });
    await act(async () => { useAppStore.setState({ authModalOpen: true }); render(<SteamAuthModal />); });
    fireEvent.click(screen.getByText('Username and code'));
    fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
    fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'wrong' } });
    await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
    expect(await screen.findByRole('alert', {}, { timeout: 5000 })).toBeTruthy();
    // Settle gate (tab==='qr' in SteamAuthModal.tsx:40): the credentials
    // attempt settled while tab==='password', so qrGenerated must stay
    // false — switching to QR shows "Show QR code", never "New QR code".
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Steam app (QR)' })); });
    expect(screen.getByRole('button', { name: 'Show QR code' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'New QR code' })).toBeNull();
  });

  it('QR label: a rejected QR attempt settling on the QR tab flips the button to "New QR code" (explicit pin)', async () => {
    invokeMock.mockImplementationOnce(async () => { throw new Error('QR session expired'); });
    await act(async () => { useAppStore.setState({ authModalOpen: true }); render(<SteamAuthModal />); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
    expect(await screen.findByRole('alert', {}, { timeout: 5000 })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'New QR code' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Show QR code' })).toBeNull();
  });

  it('QR label matrix leg: a matrix arrival (while still signing in) marks the QR code generated', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => { useAppStore.setState({ authModalOpen: true }); render(<SteamAuthModal />); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
      expect(useAppStore.getState().steamSigningIn).toBe(true);
      await act(async () => { listeners.get('steam-auth://qr-matrix')!({ payload: { matrix: [[true]] } } as never); });
      expect(useAppStore.getState().qrMatrix).toEqual([[true]]);
      expect(document.querySelector('canvas')).toBeTruthy();
      expect(screen.queryByRole('button', { name: 'Show QR code' })).toBeNull();
      // qrGenerated latch isolation: the canvas above keys off qrMatrix, not
      // qrGenerated, and the settle effect (signing-in true→false ON THE QR
      // TAB) is the OTHER latch source — asserting either alone would let
      // deleting the matrix→setQrGenerated effect (SteamAuthModal.tsx:43)
      // pass. So: leave the QR tab (settle effect is tab-gated and cannot
      // latch from the password tab), clear the matrix, settle signing-in
      // THERE, then return — the button must read "New QR code" only if the
      // matrix arrival itself latched qrGenerated. (fireEvent drives the
      // disabled tab buttons; React receives the clicks.)
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Username and code' })); });
      await act(async () => { useAppStore.setState({ qrMatrix: null }); });
      await act(async () => { useAppStore.setState({ steamSigningIn: false }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Steam app (QR)' })); });
      expect(screen.getByRole('button', { name: 'New QR code' })).toBeTruthy();
      expect(screen.queryByRole('button', { name: 'Show QR code' })).toBeNull();
    } finally { unlisten(); }
  });

  it('consecutive re-prompt code-clear: a fresh prompt with NO null gap clears the rejected code field', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => { useAppStore.setState({ authModalOpen: true }); render(<SteamAuthModal />); });
      fireEvent.click(screen.getByText('Username and code'));
      fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      await act(async () => { listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'Enter the code' } } as never); });
      fireEvent.change(screen.getByPlaceholderText('Authenticator 2FA Code'), { target: { value: 'WRONG1' } });
      invokeMock.mockImplementationOnce(async () => { throw new Error('Incorrect code'); });
      await act(async () => { fireEvent.click(screen.getByText('Verify code')); });
      expect(await screen.findByRole('alert', {}, { timeout: 5000 })).toBeTruthy();
      // The rejected submit alone does NOT clear the field (same prompt
      // identity): WRONG1 is still there for a correction retry.
      expect((screen.getByPlaceholderText('Authenticator 2FA Code') as HTMLInputElement).value).toBe('WRONG1');
      // Consecutive re-prompt: a NEW prompt object, need2Fa never null in
      // between — the prompt-identity effect must clear the field so the
      // next digit cannot append to WRONG1.
      expect(useAppStore.getState().need2Fa).toMatchObject({ prompt: 'Enter the code' });
      await act(async () => { listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'Enter a fresh code' } } as never); });
      expect(useAppStore.getState().need2Fa).toMatchObject({ prompt: 'Enter a fresh code' });
      expect((screen.getByPlaceholderText('Authenticator 2FA Code') as HTMLInputElement).value).toBe('');
    } finally { unlisten(); }
  });

  it('QR status region: generating status while pending, then the "QR code ready" live announcement with the matrix', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => { useAppStore.setState({ authModalOpen: true }); render(<SteamAuthModal />); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
      const generating = screen.getByRole('status');
      expect(generating.textContent).toContain('Generating Steam QR session...');
      expect(generating.getAttribute('aria-live')).toBe('polite');
      await act(async () => { listeners.get('steam-auth://qr-matrix')!({ payload: { matrix: [[true, false], [false, true]] } } as never); });
      expect(document.querySelector('canvas')).toBeTruthy();
      const ready = screen.getAllByRole('status').find((el) => el.textContent?.includes('QR code ready'));
      expect(ready).toBeTruthy();
      expect(ready!.getAttribute('aria-live')).toBe('polite');
      expect(screen.queryByText('Generating Steam QR session...')).toBeNull();
    } finally { unlisten(); }
  });

  it('QR-ready heading-park distinct leg: focus on <body> before the FIRST matrix (no prior park) parks on the heading', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => { useAppStore.setState({ authModalOpen: true }); render(<SteamAuthModal />); });
      // Keep a REAL control focused at flight start so the signing-in-start
      // heading park (which keys off <body>) cannot have fired: focus Close,
      // then click via fireEvent (which does not move focus in jsdom).
      const closeButton = screen.getByRole('button', { name: 'Close' });
      await act(async () => { closeButton.focus(); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
      expect(useAppStore.getState().steamSigningIn).toBe(true);
      expect(document.activeElement).toBe(closeButton);
      // Now strand focus on <body> with no heading park ever recorded, and
      // let the matrix arrive: the QR-ready effect must park on the heading.
      await act(async () => { (document.activeElement as HTMLElement | null)?.blur(); });
      expect(document.activeElement).toBe(document.body);
      const heading = screen.getByRole('heading', { name: 'Sign in to Steam' });
      expect(document.activeElement).not.toBe(heading);
      await act(async () => { listeners.get('steam-auth://qr-matrix')!({ payload: { matrix: [[true]] } } as never); });
      expect(document.querySelector('canvas')).toBeTruthy();
      expect(document.activeElement).toBe(heading);
    } finally { unlisten(); }
  });

  it('tab-switch refocus from <body>: switching panels with focus stranded on <body> lands on the new panel first control', async () => {
    await act(async () => { useAppStore.setState({ authModalOpen: true }); render(<SteamAuthModal />); });
    // QR -> password: strand on <body>, then switch.
    await act(async () => { (document.activeElement as HTMLElement | null)?.blur(); });
    expect(document.activeElement).toBe(document.body);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Username and code' })); });
    expect(document.activeElement).toBe(screen.getByPlaceholderText('Steam Username'));
    // password -> QR: strand again, switch back lands on the QR button.
    await act(async () => { (document.activeElement as HTMLElement | null)?.blur(); });
    expect(document.activeElement).toBe(document.body);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Steam app (QR)' })); });
    expect(document.activeElement).toBe(screen.getByRole('button', { name: 'Show QR code' }));
  });

  it('ACK heading-park isolating leg: clearing need2Fa WITHOUT any verify submit (code input focused -> body drop -> heading)', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => { useAppStore.setState({ authModalOpen: true }); render(<SteamAuthModal />); });
      fireEvent.click(screen.getByText('Username and code'));
      fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      await act(async () => { listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'Enter the code' } } as never); });
      const codeInput = screen.getByPlaceholderText('Authenticator 2FA Code');
      await act(async () => { codeInput.focus(); });
      expect(document.activeElement).toBe(codeInput);
      const submitsBefore = invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_submit_2fa_code').length;
      // Ack WITHOUT submitting: the store prompt disappears (the settle
      // timer in the 2FA submit finally{} cannot be the parker — no submit
      // ever ran). Replay the browser unmount drop first: in a browser
      // the code form unmounting drops its focused input to <body>, but
      // jsdom instead transfers focus to the REUSED password-form node
      // (same position/type), so blur the code input to <body> here —
      // the same drop the verify-ACK pin replays inside its submit stub.
      // The ack effect (prev need2Fa -> null) is then the ONLY parker.
      //
      // Round-28 #13 isolation: on the PASSWORD tab that claim was false —
      // the password mid-flight heading-fallback effect (condition:
      // tab=password && steamSigningIn && !need2Fa && focus on <body>)
      // re-runs on the need2Fa→null change and parks the heading itself,
      // so deleting the ack effect still passed. Neutralize every other
      // parker before the ack: end the signing-in flag (password
      // fallback needs steamSigningIn) and switch to the QR tab (its
      // fallback effect does not depend on need2Fa, so the ack change
      // cannot re-trigger it; the tab-switch effect already ran at the
      // switch). Focus is then stranded on <body> on the QR panel with
      // the ack effect as the only remaining parker.
      await act(async () => { useAppStore.setState({ steamSigningIn: false }); });
      expect(document.activeElement).toBe(codeInput); // no parker fired on the flag change
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Steam app (QR)' })); });
      expect(screen.queryByPlaceholderText('Authenticator 2FA Code')).not.toBeNull(); // R47: 2FA form stays mounted on the QR tab while need2Fa is present
      expect(screen.queryByRole('button', { name: 'Show QR code' })).toBeNull(); // R47: code form mounts on QR tab while need2Fa present (no QR panel)
      await act(async () => { (document.activeElement as HTMLElement | null)?.blur(); });
      expect(document.activeElement).toBe(document.body);
      await act(async () => { useAppStore.setState({ need2Fa: null }); });
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_submit_2fa_code')).toHaveLength(submitsBefore);
      const heading = screen.getByRole('heading', { name: 'Sign in to Steam' });
      expect(document.activeElement).toBe(heading);
      expect(document.activeElement).not.toBe(document.body);
    } finally { unlisten(); }
  });

  it('backdrop button 1/2 no-close legs: middle (1) and right (2) mousedown on the backdrop itself do not close; left (0) does', async () => {
    await act(async () => { useAppStore.setState({ authModalOpen: true }); render(<SteamAuthModal />); });
    const dialog = screen.getByRole('dialog', { name: 'Sign in to Steam' });
    const backdrop = dialog.parentElement!;
    fireEvent.mouseDown(backdrop, { button: 2 });
    expect(useAppStore.getState().authModalOpen).toBe(true);
    fireEvent.mouseDown(backdrop, { button: 1 });
    expect(useAppStore.getState().authModalOpen).toBe(true);
    fireEvent.mouseDown(backdrop, { button: 0 });
    expect(useAppStore.getState().authModalOpen).toBe(false);
  });

  it('round-43 #95: START sync-throw (QR) — a synchronously throwing start action surfaces its error and clears the starting latch (retry works)', async () => {
    const realStart = useAppStore.getState().startSteamQrLogin;
    await act(async () => {
      useAppStore.setState({
        authModalOpen: true,
        startSteamQrLogin: (() => { throw new Error('qr start sync exploded43'); }) as never,
      });
      render(<SteamAuthModal />);
    });
    try {
      const qrBtn = screen.getByRole('button', { name: 'Show QR code' });
      await act(async () => { fireEvent.click(qrBtn); });
      await vi.waitFor(() => expect(useAppStore.getState().steamAuthError).toBe('qr start sync exploded43'));
      expect(await screen.findByText(/qr start sync exploded43/)).toBeTruthy();
      // Latch cleared: the QR button is live again (startingAttempt
      // released in the finally, tabs enabled) — a stranded latch
      // would leave it disabled forever.
      await vi.waitFor(() => expect((screen.getByRole('button', { name: 'Show QR code' }) as HTMLButtonElement).disabled).toBe(false));
      // Heal the action: the same click now starts for real.
      await act(async () => { useAppStore.setState({ startSteamQrLogin: realStart }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
      await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_login_qr')).toBe(true));
    } finally {
      await act(async () => { useAppStore.setState({ startSteamQrLogin: realStart }); });
    }
  });

  it('round-43 #95: START sync-throw (credentials) — a synchronously throwing submit action surfaces its error, clears the latch, form retryable', async () => {
    const realSubmit = useAppStore.getState().submitSteamCredentials;
    await act(async () => {
      useAppStore.setState({
        authModalOpen: true,
        submitSteamCredentials: (() => { throw new Error('creds sync exploded43'); }) as never,
      });
      render(<SteamAuthModal />);
    });
    try {
      fireEvent.click(screen.getByText('Username and code'));
      fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      await vi.waitFor(() => expect(useAppStore.getState().steamAuthError).toBe('creds sync exploded43'));
      expect(await screen.findByText(/creds sync exploded43/)).toBeTruthy();
      // Latch cleared: Sign In live again (no stranded startingAttempt).
      await vi.waitFor(() => expect((screen.getByText('Sign In') as HTMLButtonElement).disabled).toBe(false));
      // Heal + retry reaches the real invoke (the first submit cleared
      // the password field, so refill it — jsdom validation would
      // otherwise block the resubmit).
      await act(async () => { useAppStore.setState({ submitSteamCredentials: realSubmit }); });
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw2' } });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_login_credentials')).toBe(true));
    } finally {
      await act(async () => { useAppStore.setState({ submitSteamCredentials: realSubmit }); });
    }
  });

  it('round-43 #95: 2FA sync-throw — a synchronously throwing verify action surfaces its error and clears the verifying latch (retry works)', async () => {
    const unlisten = await initStoreListeners();
    try {
      const realSubmit2fa = useAppStore.getState().submitSteam2FaCode;
      await act(async () => {
        useAppStore.setState({ authModalOpen: true });
        render(<SteamAuthModal />);
      });
      fireEvent.click(screen.getByText('Username and code'));
      fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
      fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw' } });
      await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
      await act(async () => {
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'Enter the code' } } as never);
      });
      const codeInput = screen.getByPlaceholderText('Authenticator 2FA Code');
      fireEvent.change(codeInput, { target: { value: 'AB12C' } });
      // Verify action throws SYNCHRONOUSLY (non-async stub).
      await act(async () => {
        useAppStore.setState({ submitSteam2FaCode: (() => { throw new Error('2fa sync exploded43'); }) as never });
      });
      await act(async () => { fireEvent.click(screen.getByText('Verify code')); });
      await vi.waitFor(() => expect(useAppStore.getState().steamAuthError).toBe('2fa sync exploded43'));
      expect(await screen.findByText(/2fa sync exploded43/)).toBeTruthy();
      // Verifying latch cleared: button back to its resting label/enabled.
      await vi.waitFor(() => expect(screen.getByRole('button', { name: 'Verify code' })).toBeTruthy());
      expect((screen.getByRole('button', { name: 'Verify code' }) as HTMLButtonElement).disabled).toBe(false);
      // Heal + retry reaches the real invoke.
      await act(async () => { useAppStore.setState({ submitSteam2FaCode: realSubmit2fa }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Verify code' })); });
      await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_submit_2fa_code')).toBe(true));
    } finally {
      await act(async () => { useAppStore.setState({ submitSteam2FaCode: initial.submitSteam2FaCode }); });
      unlisten();
    }
  });

  it('round-44 #95: hostile safeErrorText legs — throwing message getter / throwing toString degrade to Unknown error; custom toString surfaces; latch cleared each time (retryable)', async () => {
    const realSubmit = useAppStore.getState().submitSteamCredentials;
    await act(async () => {
      useAppStore.setState({ authModalOpen: true });
      render(<SteamAuthModal />);
    });
    try {
      fireEvent.click(screen.getByText('Username and code'));
      fireEvent.change(screen.getByPlaceholderText('Steam Username'), { target: { value: 'ian' } });
      const throwingMessage = new Error('hidden44');
      Object.defineProperty(throwingMessage, 'message', {
        configurable: true,
        get: () => { throw new Error('message getter exploded44'); },
      });
      const legs: Array<{ label: string; rejection: unknown; expected: string }> = [
        // Error.prototype.toString reads .message too — both throw.
        { label: 'throwing message getter', rejection: throwingMessage, expected: 'Unknown error' },
        { label: 'throwing toString (plain object)', rejection: { toString: () => { throw new Error('toString exploded44'); } }, expected: 'Unknown error' },
        { label: 'custom toString', rejection: { toString: () => 'hostile steam text44' }, expected: 'hostile steam text44' },
        { label: 'empty-message Error', rejection: new Error(''), expected: 'Error' },
      ];
      for (const { label, rejection, expected } of legs) {
        await act(async () => {
          useAppStore.setState({
            steamAuthError: null,
            submitSteamCredentials: (async () => { throw rejection; }) as never,
          });
        });
        fireEvent.change(screen.getByPlaceholderText('Steam Password'), { target: { value: 'pw44' } });
        await act(async () => { fireEvent.click(screen.getByText('Sign In')); });
        await vi.waitFor(() => expect(useAppStore.getState().steamAuthError, label).toBe(expected));
        expect(await screen.findByText(new RegExp(expected === 'Unknown error' ? 'Unknown error' : expected)), label).toBeTruthy();
        // Latch cleared every time: Sign In live again for the retry.
        await vi.waitFor(() => expect((screen.getByText('Sign In') as HTMLButtonElement).disabled, label).toBe(false));
      }
    } finally {
      await act(async () => { useAppStore.setState({ submitSteamCredentials: realSubmit }); });
    }
  });

  it('round-48 #95: QR dimension cap legs — 513 rows / 513 cols / one 513-wide row among 512s all render the retry state (no canvas); exactly-512 rows and cols still paint', async () => {
    const sparseRow = (cols: number) => [true, ...Array.from({ length: cols - 1 }, () => false)];
    const rejectShapes: Array<{ label: string; matrix: unknown }> = [
      { label: '513 rows', matrix: Array.from({ length: 513 }, () => [true]) },
      { label: '513 cols (one row)', matrix: [sparseRow(513)] },
      { label: '512 rows with a 513-wide last row', matrix: [...Array.from({ length: 511 }, () => [true]), sparseRow(513)] },
      { label: 'one 513-wide row among 512 rows', matrix: [...Array.from({ length: 256 }, () => sparseRow(512)), sparseRow(513)] },
    ];
    for (const { label, matrix } of rejectShapes) {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true, qrMatrix: matrix as never });
        render(<SteamAuthModal />);
      });
      expect(document.querySelector('canvas'), label).toBeNull();
      expect(screen.queryByText('QR code ready'), label).toBeNull();
      expect(screen.getByRole('button', { name: /QR code/ }), label).toBeTruthy();
      cleanup();
    }
    expect(ctx.rects).toEqual([]);
    // Exactly 512 rows: paints (canvas height (512 + 8) * 5).
    {
      const matrix = Array.from({ length: 512 }, () => [true]);
      await act(async () => {
        useAppStore.setState({ authModalOpen: true, qrMatrix: matrix });
        render(<SteamAuthModal />);
      });
      const canvas = document.querySelector('canvas')!;
      expect(canvas, '512 rows paints').not.toBeNull();
      expect(canvas.height).toBe((512 + 8) * 5);
      expect(ctx.rects.length).toBe(512 + 1); // background + one dark cell per row
      cleanup();
      ctx.rects.length = 0;
    }
    // Exactly 512 cols: paints (canvas width (512 + 8) * 5).
    {
      const matrix = [sparseRow(512)];
      await act(async () => {
        useAppStore.setState({ authModalOpen: true, qrMatrix: matrix });
        render(<SteamAuthModal />);
      });
      const canvas = document.querySelector('canvas')!;
      expect(canvas, '512 cols paints').not.toBeNull();
      expect(canvas.width).toBe((512 + 8) * 5);
      expect(ctx.rects.length).toBe(2); // background + the single dark cell
    }
  });

  it('round-50 #95: signing-in x corrupt/draw-failure PRIORITY — corrupt matrix and draw failure each outrank Generating while steamSigningIn stands (retry button, no canvas, no Generating); no-matrix control keeps Generating; usable matrix while signing in still paints (tabs disabled)', async () => {
    // Control: signing in + NO matrix — the legit generating window.
    await act(async () => {
      useAppStore.setState({ authModalOpen: true, steamSigningIn: true, qrMatrix: null as never });
      render(<SteamAuthModal />);
    });
    expect(screen.getByText('Generating Steam QR session...')).toBeTruthy();
    expect(document.querySelector('canvas')).toBeNull();
    cleanup();
    // Corrupt shapes while signing in: retry outranks Generating.
    for (const [label, matrix] of [
      ['all-light', [[false, false], [false, false]]],
      ['empty-row', [[]]],
      ['ragged corrupt row', [[true], 'not-a-row']],
    ] as Array<[string, unknown]>) {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true, steamSigningIn: true, qrMatrix: matrix as never });
        render(<SteamAuthModal />);
      });
      expect(document.querySelector('canvas'), label).toBeNull();
      expect(screen.queryByText('Generating Steam QR session...'), label).toBeNull();
      expect(screen.queryByText('QR code ready'), label).toBeNull();
      expect(screen.getByRole('button', { name: /Show QR code|New QR code/ }), label).toBeTruthy();
      cleanup();
    }
    // Draw failure (null ctx) on a usable matrix while signing in.
    vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(() => null as never);
    await act(async () => {
      useAppStore.setState({ authModalOpen: true, steamSigningIn: true, qrMatrix: [[true, false], [false, true]] as never });
      render(<SteamAuthModal />);
    });
    expect(document.querySelector('canvas'), 'draw-failure').toBeNull();
    expect(screen.queryByText('Generating Steam QR session...'), 'draw-failure').toBeNull();
    expect(screen.getByRole('button', { name: /Show QR code|New QR code/ }), 'draw-failure').toBeTruthy();
    cleanup();
    // Usable matrix + healthy ctx while signing in: canvas paints, tabs disabled.
    vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(
      () => ctx as unknown as CanvasRenderingContext2D,
    );
    ctx.rects.length = 0;
    await act(async () => {
      useAppStore.setState({ authModalOpen: true, steamSigningIn: true, qrMatrix: [[true, false], [false, true]] as never });
      render(<SteamAuthModal />);
    });
    expect(document.querySelector('canvas'), 'usable signing-in').toBeTruthy();
    expect(screen.getByText('QR code ready'), 'usable signing-in').toBeTruthy();
    expect(screen.queryByText('Generating Steam QR session...'), 'usable signing-in').toBeNull();
    expect((screen.getByRole('button', { name: 'Steam app (QR)' }) as HTMLButtonElement).disabled).toBe(true);
    expect(ctx.rects.length).toBeGreaterThan(0);
  });
});

describe('round-52 #94/#95 SteamAuthModal legs', () => {
  it('round-52 #94: Verify-BUTTON-focused park — submitting from the focused Verify button parks focus on the heading for the whole verifying flight (not <body>), and the settle refocuses the code input from that park', async () => {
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
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'Enter the code' } } as never);
      });
      fireEvent.change(screen.getByPlaceholderText('Authenticator 2FA Code'), { target: { value: 'AB12C' } });
      const heading = screen.getByRole('heading', { name: 'Sign in to Steam' });
      const verifyBtn = screen.getByRole('button', { name: 'Verify code' }) as HTMLButtonElement;
      // Focus the BUTTON itself (not the code input): its onFocus arms
      // the verify-button record the verifying-start park requires.
      await act(async () => { verifyBtn.focus(); });
      expect(document.activeElement).toBe(verifyBtn);
      let releaseSubmit!: (v: unknown) => void;
      const submitGate = new Promise<unknown>((resolve) => { releaseSubmit = resolve; });
      invokeMock.mockImplementationOnce(() => submitGate);
      // Browser disable-drop replayed at the commit: a real browser
      // drops the focused Verify button's focus to <body> when the
      // verifying render disables it, BEFORE effects run. jsdom keeps
      // focus on the disabled button, so blur it in the capture phase
      // of the same click (pre-commit), letting the park effect see
      // the dropped focus exactly as the browser commit produced it.
      const dropFocusOnClick = (e: Event) => { if (e.target === verifyBtn) verifyBtn.blur(); };
      window.addEventListener('click', dropFocusOnClick, true);
      try {
        await act(async () => { fireEvent.click(verifyBtn); });
      } finally {
        window.removeEventListener('click', dropFocusOnClick, true);
      }
      expect(screen.getByRole('button', { name: 'Verifying…' })).toBeTruthy();
      // Parked on the heading for the whole flight — never stranded on
      // <body> by the disabled button, and not on the code input.
      expect(document.activeElement).toBe(heading);
      expect(document.activeElement).not.toBe(document.body);
      const codeInput = screen.getByPlaceholderText('Authenticator 2FA Code') as HTMLElement;
      expect(document.activeElement).not.toBe(codeInput);
      // Settle: the successful submit acks the prompt (need2Fa clears,
      // the form unmounts) — the settle re-parks on the heading rather
      // than stranding focus on <body> or the detached input.
      await act(async () => { releaseSubmit(null); });
      await vi.waitFor(() => expect(useAppStore.getState().need2Fa).toBeNull());
      await vi.waitFor(() => expect(document.activeElement).toBe(heading));
      expect(screen.queryByRole('button', { name: 'Verify code' })).toBeNull();
      expect(document.activeElement).not.toBe(codeInput);
    } finally {
      unlisten();
    }
  });

  it('round-52 #95: QR matrix FLIP-BETWEEN-PHASES (same mount) — usable paints, corrupt swaps to the retry state with no draw, a new usable size repaints at the new dimensions, and signing-in flips keep the corrupt>Generating priority without remounting', async () => {
    await act(async () => {
      useAppStore.setState({ authModalOpen: true, steamSigningIn: false, qrMatrix: [[true, false], [false, true]] as never });
      render(<SteamAuthModal />);
    });
    expect(document.querySelector('canvas')).toBeTruthy();
    expect(screen.getByText('QR code ready')).toBeTruthy();
    const rectsAfterFirstPaint = ctx.rects.length;
    expect(rectsAfterFirstPaint).toBeGreaterThan(0);
    // Flip usable → corrupt (ragged): retry state, canvas gone, NO draw.
    await act(async () => {
      useAppStore.setState({ qrMatrix: [[true], 'not-a-row'] as never });
    });
    expect(document.querySelector('canvas')).toBeNull();
    expect(screen.queryByText('QR code ready')).toBeNull();
    expect(screen.getByRole('button', { name: /Show QR code|New QR code/ })).toBeTruthy();
    expect(ctx.rects.length).toBe(rectsAfterFirstPaint);
    // Flip corrupt → usable at a NEW size: canvas returns at 3 cols.
    await act(async () => {
      useAppStore.setState({ qrMatrix: [[true, true, false], [false, true, false], [true, false, true]] as never });
    });
    const canvas = document.querySelector('canvas') as HTMLCanvasElement;
    expect(canvas).toBeTruthy();
    expect(screen.getByText('QR code ready')).toBeTruthy();
    expect(canvas.width).toBe((3 + 8) * 5);
    expect(ctx.rects.length).toBeGreaterThan(rectsAfterFirstPaint);
    // Flip signing-in on with the usable matrix: still paints.
    await act(async () => { useAppStore.setState({ steamSigningIn: true }); });
    expect(document.querySelector('canvas')).toBeTruthy();
    expect(screen.queryByText('Generating Steam QR session...')).toBeNull();
    // Flip to corrupt WHILE signing in: retry outranks Generating.
    const rectsBeforeCorrupt = ctx.rects.length;
    await act(async () => {
      useAppStore.setState({ qrMatrix: [[false, false], [false, false]] as never });
    });
    expect(document.querySelector('canvas')).toBeNull();
    expect(screen.queryByText('Generating Steam QR session...')).toBeNull();
    expect(screen.queryByText('QR code ready')).toBeNull();
    expect(screen.getByRole('button', { name: /Show QR code|New QR code/ })).toBeTruthy();
    expect(ctx.rects.length).toBe(rectsBeforeCorrupt);
    // Flip back to usable while signing in: paints again.
    await act(async () => {
      useAppStore.setState({ qrMatrix: [[true, false], [false, true]] as never });
    });
    expect(document.querySelector('canvas')).toBeTruthy();
    expect(screen.getByText('QR code ready')).toBeTruthy();
    expect(ctx.rects.length).toBeGreaterThan(rectsBeforeCorrupt);
  });

  it('round-53 #94: QR RAGGED-ROW matrices (all-array rows, unequal lengths) are CORRUPT — shorter row, longer row, and empty-row variants each swap to the retry state with NO canvas and NO draw; a rectangular heal repaints', async () => {
    await act(async () => {
      useAppStore.setState({ authModalOpen: true, steamSigningIn: false, qrMatrix: [[true, false], [false, true]] as never });
      render(<SteamAuthModal />);
    });
    expect(document.querySelector('canvas')).toBeTruthy();
    expect(screen.getByText('QR code ready')).toBeTruthy();
    const rectsBaseline = ctx.rects.length;
    expect(rectsBaseline).toBeGreaterThan(0);
    const raggedCases: Array<[string, unknown]> = [
      ['shorter second row', [[true, false, true], [true], [true, false, true]]],
      ['longer second row', [[true], [true, false, true]]],
      ['empty row', [[true, false], []]],
      ['ragged last row only', [[true, false], [false, true], [true]]],
    ];
    for (const [label, matrix] of raggedCases) {
      await act(async () => { useAppStore.setState({ qrMatrix: matrix as never }); });
      expect(document.querySelector('canvas'), label).toBeNull();
      expect(screen.queryByText('QR code ready'), label).toBeNull();
      expect(screen.getByRole('button', { name: /Show QR code|New QR code/ }), label).toBeTruthy();
      expect(ctx.rects.length, label).toBe(rectsBaseline); // distorted draw never attempted
    }
    // Heal: a rectangular matrix repaints.
    await act(async () => {
      useAppStore.setState({ qrMatrix: [[true, false], [false, true]] as never });
    });
    expect(document.querySelector('canvas')).toBeTruthy();
    expect(screen.getByText('QR code ready')).toBeTruthy();
    expect(ctx.rects.length).toBeGreaterThan(rectsBaseline);
  });

  it('round-53 #95: SteamAuth MOUSE-submit (no Verify focus) park — a WKWebView mouse submit that never focuses the Verify button (focus drops to <body> at click) still parks on the heading for the whole verifying flight, and the ack settle re-parks there', async () => {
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
        listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'totp', prompt: 'Enter the code' } } as never);
      });
      fireEvent.change(screen.getByPlaceholderText('Authenticator 2FA Code'), { target: { value: 'AB12C' } });
      const heading = screen.getByRole('heading', { name: 'Sign in to Steam' });
      const verifyBtn = screen.getByRole('button', { name: 'Verify code' }) as HTMLButtonElement;
      const codeInput = screen.getByPlaceholderText('Authenticator 2FA Code') as HTMLElement;
      // Mouse flow: focus is on the CODE INPUT; the Verify button is NEVER
      // focused (no .focus() call, no onFocus record). The mousedown drops
      // the input's focus to <body> without focusing the button (WKWebView
      // mouse behavior) — replayed here in the click capture phase.
      await act(async () => { codeInput.focus(); });
      expect(document.activeElement).toBe(codeInput);
      expect(document.activeElement).not.toBe(verifyBtn);
      let releaseSubmit!: (v: unknown) => void;
      const submitGate = new Promise<unknown>((resolve) => { releaseSubmit = resolve; });
      invokeMock.mockImplementationOnce(() => submitGate);
      const dropFocusOnClick = (e: Event) => { if (e.target === verifyBtn) (document.activeElement as HTMLElement | null)?.blur(); };
      window.addEventListener('click', dropFocusOnClick, true);
      try {
        await act(async () => { fireEvent.click(verifyBtn); });
      } finally {
        window.removeEventListener('click', dropFocusOnClick, true);
      }
      expect(document.activeElement).not.toBe(verifyBtn);
      expect(screen.getByRole('button', { name: 'Verifying…' })).toBeTruthy();
      // Unconditional verifying-start park (subject to stranded <body>):
      // heading for the WHOLE flight even though Verify never held focus.
      expect(document.activeElement).toBe(heading);
      expect(document.activeElement).not.toBe(document.body);
      expect(document.activeElement).not.toBe(codeInput);
      await act(async () => { releaseSubmit(null); });
      await vi.waitFor(() => expect(useAppStore.getState().need2Fa).toBeNull());
      await vi.waitFor(() => expect(document.activeElement).toBe(heading));
      expect(screen.queryByRole('button', { name: 'Verify code' })).toBeNull();
    } finally {
      unlisten();
    }
  });

  it('round-53 #95: QR RAGGED matrix via EVENT while signing in — a rigged qr-matrix event with ragged rows lands in the store but renders the retry state (no canvas, no draw, no Generating text); a rectangular event then paints', async () => {
    const unlisten = await initStoreListeners();
    try {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true });
        render(<SteamAuthModal />);
      });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Show QR code' })); });
      expect(invokeMock).toHaveBeenCalledWith('steam_login_qr', undefined);
      expect(screen.getByText('Generating Steam QR session...')).toBeTruthy();
      const rectsBefore = ctx.rects.length;
      await act(async () => {
        listeners.get('steam-auth://qr-matrix')!({ payload: { matrix: [[true, false, true], [true]] } } as never);
      });
      expect(useAppStore.getState().qrMatrix).toEqual([[true, false, true], [true]]);
      expect(document.querySelector('canvas')).toBeNull();
      expect(screen.queryByText('QR code ready')).toBeNull();
      expect(screen.queryByText('Generating Steam QR session...')).toBeNull();
      expect(screen.getByRole('button', { name: /New QR code|Show QR code/ })).toBeTruthy();
      expect(ctx.rects.length).toBe(rectsBefore);
      await act(async () => {
        listeners.get('steam-auth://qr-matrix')!({ payload: { matrix: [[true, false], [false, true]] } } as never);
      });
      expect(document.querySelector('canvas')).toBeTruthy();
      expect(screen.getByText('QR code ready')).toBeTruthy();
      expect(ctx.rects.length).toBeGreaterThan(rectsBefore);
    } finally {
      unlisten();
    }
  });
});
