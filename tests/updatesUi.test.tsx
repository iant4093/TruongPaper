// @vitest-environment jsdom
// tests/updatesUi.test.tsx — SettingsView Updates section CLICK legs against a
// controllable services/updates double (round-37 #14): a stale check landing
// after an install started must be discarded wholesale, and a backup hold
// must disable both Check and Install. The store-level updater service itself
// is pinned in updates.test.ts; here only the VIEW wiring (click handlers,
// seq token, busy gates, message state) is under test.
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';

const appVersionMock = vi.fn(async () => '1.0.0');
const availableMock = vi.fn(() => null as unknown);
const checkMock = vi.fn(async (..._a: unknown[]) => null as unknown);
const installMock = vi.fn(async (..._a: unknown[]): Promise<void> => undefined);
const onUpdateChangeMock = vi.fn((..._a: unknown[]) => () => {});

vi.mock('../src/services/updates', () => ({
  appVersion: () => appVersionMock(),
  availableUpdate: () => availableMock(),
  checkForUpdate: (...a: unknown[]) => checkMock(...a),
  installUpdate: (...a: unknown[]) => installMock(...a),
  onUpdateChange: (...a: unknown[]) => onUpdateChangeMock(...a),
}));

import { installBrowserPreviewMocksIfNeeded } from '../src/dev/mockTauri';
import { SettingsView } from '../src/components/views/SettingsView';
import { useAppStore } from '../src/store/useAppStore';
import { useFeedback } from '../src/store/feedback';
import { getSettingsBusyState, setSettingsBusy } from '../src/components/settingsBusy';

const initial = useAppStore.getState();
const initialBusy = getSettingsBusyState();
const FAKE_UPDATE = { version: '9.9.9', currentVersion: '1.0.0', date: null, notes: null };

beforeAll(() => {
  installBrowserPreviewMocksIfNeeded();
});

beforeEach(async () => {
  appVersionMock.mockReset();
  appVersionMock.mockResolvedValue('1.0.0');
  availableMock.mockReset();
  availableMock.mockReturnValue(null);
  checkMock.mockReset();
  // Round-40 #42: reinstall the default after the reset (like every
  // sibling mock above) — a bare mockReset leaves checkMock returning
  // `undefined`, so a test that triggers a check without scripting one
  // would drive the real checkForUpdate with an undefined result
  // instead of the documented null (no-update) default.
  checkMock.mockImplementation(async () => null as unknown);
  installMock.mockReset();
  installMock.mockResolvedValue(undefined);
  onUpdateChangeMock.mockReset();
  onUpdateChangeMock.mockReturnValue(() => {});
  // Load real settings through the mock backend so SettingsView renders its
  // body (not the Loading… gate), exactly as App's init would.
  await useAppStore.getState().refreshAll();
  expect(useAppStore.getState().settings).toBeTruthy();
});

afterEach(() => {
  cleanup();
  localStorage.clear();
  setSettingsBusy({ ...initialBusy });
  useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
  useAppStore.setState(initial, true);
});

const renderSettings = async () => {
  await act(async () => { render(<SettingsView />); });
};
const checkBtn = () => screen.getByRole('button', { name: /Check for Updates|Checking…/ });
// The Updates card's own status span (other role=status nodes exist elsewhere
// in Settings): scope to the Check button's row.
const statusText = () => checkBtn().parentElement?.querySelector('[role="status"]')?.textContent ?? null;

describe('SettingsView updates (round-37 #14)', () => {
  it('positive leg: clicking Check shows Checking…, then publishes the check result message and clears checking', async () => {
    // Round-38 #16: GATE the check promise so the Checking… intermediate
    // is observable BEFORE release — with an immediately-resolved mock the
    // label flips back inside the same act flush and a dead checking
    // render (never showing Checking…) would pass the settle asserts.
    let releaseCheck!: (found: unknown) => void;
    const checkGate = new Promise<unknown>((resolve) => { releaseCheck = resolve; });
    checkMock.mockImplementation(() => checkGate);
    await renderSettings();
    await act(async () => { fireEvent.click(checkBtn()); });
    expect(checkMock).toHaveBeenCalledTimes(1);
    // Intermediate state, before release: Checking… label, button disabled,
    // checking flag set in the busy registry.
    expect(checkBtn().textContent).toContain('Checking…');
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(true);
    expect(getSettingsBusyState().checking).toBe(true);
    expect(statusText()).toBe('');
    await act(async () => { releaseCheck(null); });
    await vi.waitFor(() => expect(statusText()).toBe('You are on the latest version'));
    // Checking cleared: the button is live again with its resting label.
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(false);
    expect(checkBtn().textContent).toContain('Check for Updates');
    expect(getSettingsBusyState().checking).toBe(false);
  });

  it('stale check discarded after install starts: a check resolving mid-install must not overwrite the install message or flip checking', async () => {
    availableMock.mockReturnValue(FAKE_UPDATE);
    let releaseCheck!: (found: unknown) => void;
    const checkGate = new Promise<unknown>((resolve) => { releaseCheck = resolve; });
    checkMock.mockImplementation(() => checkGate);
    let releaseInstall!: () => void;
    const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
    installMock.mockImplementation(() => installGate);
    await renderSettings();
    const installBtn = () => screen.getByRole('button', { name: /Install 9\.9\.9/ });
    expect(installBtn().textContent).toContain('Install 9.9.9');
    // Start the check AND the install in the SAME batch, check first.
    // This is the same-tick race the seq token exists for: the check
    // handler runs (seq=1, promise pending), then the install handler
    // runs (bumps seq to 2, clears checking) — all before the checking
    // render disables Install, which is the only window in which an
    // install can start over an in-flight check.
    await act(async () => {
      fireEvent.click(checkBtn());
      fireEvent.click(installBtn());
    });
    expect(checkMock).toHaveBeenCalledTimes(1);
    expect(installMock).toHaveBeenCalledTimes(1);
    expect(statusText()).toBe('Downloading update…');
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(true); // installing gate
    // Round-38 #16 checking-flip leg (precondition): the install handler
    // already cleared checking, so the resting label shows and the
    // registry flag reads false UNDER the install gate.
    expect(checkBtn().textContent).toContain('Check for Updates');
    expect(checkBtn().textContent).not.toContain('Checking…');
    expect(getSettingsBusyState().checking).toBe(false);
    // The stale check now resolves with a DISTINCT result: discarded
    // entirely — message/progress/checking untouched by it.
    await act(async () => { releaseCheck({ version: '8.8.8', currentVersion: '1.0.0', date: null, notes: null }); });
    await act(async () => {});
    expect(statusText()).toBe('Downloading update…');
    expect(statusText()).not.toContain('8.8.8');
    expect(statusText()).not.toContain('latest version');
    // …and the stale check's finally must not FLIP checking back on (nor
    // re-show the Checking… label) under the install: registry flag and
    // button label both stay at the install-cleared state. A stale
    // finally that re-set checking would flip the label to Checking…
    // here even though the message assert above still passed.
    expect(getSettingsBusyState().checking).toBe(false);
    expect(checkBtn().textContent).toContain('Check for Updates');
    expect(checkBtn().textContent).not.toContain('Checking…');
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(true); // still installing gate
    // Settle the install: installing clears (its own finally), the stale
    // check's finally must not have flipped anything either.
    await act(async () => { releaseInstall(); });
    await vi.waitFor(() => expect((checkBtn() as HTMLButtonElement).disabled).toBe(false));
    expect(checkBtn().textContent).toContain('Check for Updates');
    expect(checkBtn().textContent).not.toContain('Checking…');
    expect(getSettingsBusyState().checking).toBe(false);
    expect(statusText()).toBe('Downloading update…');
  });

  it('round-39 #16: stale check settling while a NEWER check is in flight must not clear the newer checking flag', async () => {
    availableMock.mockReturnValue(FAKE_UPDATE);
    // Check #1 gated (stale-to-be), check #2 gated (the newer in-flight
    // check): hand out gates per call order.
    let releaseFirst!: (found: unknown) => void;
    const firstGate = new Promise<unknown>((resolve) => { releaseFirst = resolve; });
    let releaseSecond!: (found: unknown) => void;
    const secondGate = new Promise<unknown>((resolve) => { releaseSecond = resolve; });
    let checkCalls = 0;
    checkMock.mockImplementation(() => {
      checkCalls += 1;
      return checkCalls === 1 ? firstGate : secondGate;
    });
    installMock.mockResolvedValue(undefined);
    await renderSettings();
    const installBtn = () => screen.getByRole('button', { name: /Install 9\.9\.9/ });
    // Check #1 starts (seq 1, checking on), then an install starts in the
    // same batch (seq bumps to 2, checking cleared by the install) and
    // settles — the only window where a second check can start while
    // check #1 is still in flight.
    await act(async () => {
      fireEvent.click(checkBtn());
      fireEvent.click(installBtn());
    });
    expect(checkMock).toHaveBeenCalledTimes(1);
    expect(installMock).toHaveBeenCalledTimes(1);
    await vi.waitFor(() => expect((checkBtn() as HTMLButtonElement).disabled).toBe(false));
    expect(getSettingsBusyState().checking).toBe(false);
    // NEWER check #2 starts (seq 3): checking flips back ON.
    await act(async () => { fireEvent.click(checkBtn()); });
    expect(checkMock).toHaveBeenCalledTimes(2);
    expect(checkBtn().textContent).toContain('Checking…');
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(true);
    expect(getSettingsBusyState().checking).toBe(true);
    expect(statusText()).toBe('');
    // STALE check #1 now resolves with a DISTINCT result: discarded
    // wholesale — and its finally must NOT clear check #2's checking
    // flag (an unguarded finally would flip checking false here, under
    // the still-pending newer check).
    await act(async () => { releaseFirst({ version: '8.8.8', currentVersion: '1.0.0', date: null, notes: null }); });
    await act(async () => {});
    expect(getSettingsBusyState().checking).toBe(true);
    expect(checkBtn().textContent).toContain('Checking…');
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(true);
    expect(statusText()).toBe('');
    expect(statusText()).not.toContain('8.8.8');
    // The newer check settles: ITS result publishes, checking clears.
    await act(async () => { releaseSecond(null); });
    await vi.waitFor(() => expect(statusText()).toBe('You are on the latest version'));
    expect(getSettingsBusyState().checking).toBe(false);
    expect(checkBtn().textContent).toContain('Check for Updates');
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(false);
  });

  it('round-45 #96: stale check REJECTION twin — a stale check rejecting while a newer check is in flight must not clear checking or publish its error', async () => {
    availableMock.mockReturnValue(FAKE_UPDATE);
    let rejectFirst!: (err: Error) => void;
    const firstGate = new Promise<unknown>((_resolve, reject) => { rejectFirst = reject; });
    let releaseSecond!: (found: unknown) => void;
    const secondGate = new Promise<unknown>((resolve) => { releaseSecond = resolve; });
    let checkCalls = 0;
    checkMock.mockImplementation(() => {
      checkCalls += 1;
      return checkCalls === 1 ? firstGate : secondGate;
    });
    installMock.mockResolvedValue(undefined);
    await renderSettings();
    const installBtn = () => screen.getByRole('button', { name: /Install 9\.9\.9/ });
    // Same supersede window as the resolution twin above: check #1,
    // install (bumps seq), settle install, then newer check #2.
    await act(async () => {
      fireEvent.click(checkBtn());
      fireEvent.click(installBtn());
    });
    expect(checkMock).toHaveBeenCalledTimes(1);
    expect(installMock).toHaveBeenCalledTimes(1);
    await vi.waitFor(() => expect((checkBtn() as HTMLButtonElement).disabled).toBe(false));
    expect(getSettingsBusyState().checking).toBe(false);
    await act(async () => { fireEvent.click(checkBtn()); });
    expect(checkMock).toHaveBeenCalledTimes(2);
    expect(checkBtn().textContent).toContain('Checking…');
    expect(getSettingsBusyState().checking).toBe(true);
    expect(statusText()).toBe('');
    // STALE check #1 now REJECTS: discarded wholesale — its catch must
    // not publish the stale error text, and its finally must not clear
    // check #2's checking flag (the rejection-arm twin of the leg above).
    await act(async () => { rejectFirst(new Error('stale check exploded96')); });
    await act(async () => {});
    expect(getSettingsBusyState().checking).toBe(true);
    expect(checkBtn().textContent).toContain('Checking…');
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(true);
    expect(statusText()).toBe('');
    expect(statusText()).not.toContain('stale check exploded96');
    // The newer check settles: ITS result publishes, checking clears.
    await act(async () => { releaseSecond(null); });
    await vi.waitFor(() => expect(statusText()).toBe('You are on the latest version'));
    expect(getSettingsBusyState().checking).toBe(false);
    expect(checkBtn().textContent).toContain('Check for Updates');
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(false);
  });

  it('backup-busy disables Check + Install (import and export holds): clicks refused, no check/install calls, re-enabled on clear', async () => {
    availableMock.mockReturnValue(FAKE_UPDATE);
    checkMock.mockResolvedValue(null);
    await renderSettings();
    const installBtn = () => screen.getByRole('button', { name: /Install 9\.9\.9/ }) as HTMLButtonElement;
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(false);
    expect(installBtn().disabled).toBe(false);
    for (const hold of ['import', 'export'] as const) {
      await act(async () => { setSettingsBusy({ backupAction: hold }); });
      expect((checkBtn() as HTMLButtonElement).disabled, `${hold}: check disabled`).toBe(true);
      expect(installBtn().disabled, `${hold}: install disabled`).toBe(true);
      await act(async () => { fireEvent.click(checkBtn()); });
      await act(async () => { fireEvent.click(installBtn()); });
      await act(async () => {});
      expect(checkMock).not.toHaveBeenCalled();
      expect(installMock).not.toHaveBeenCalled();
      await act(async () => { setSettingsBusy({ backupAction: null }); });
      expect((checkBtn() as HTMLButtonElement).disabled).toBe(false);
      expect(installBtn().disabled).toBe(false);
    }
  });

  it('round-42 #96: found branch — a check resolving an update publishes "TruongPaper <version> is available" and clears checking', async () => {
    checkMock.mockResolvedValue({ version: '9.9.9', currentVersion: '1.0.0', date: null, notes: null });
    await renderSettings();
    await act(async () => { fireEvent.click(checkBtn()); });
    await vi.waitFor(() => expect(statusText()).toBe('TruongPaper 9.9.9 is available'));
    expect(getSettingsBusyState().checking).toBe(false);
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(false);
    expect(checkBtn().textContent).toContain('Check for Updates');
  });

  it('round-42 #96: check rejection — an Error publishes its message and clears checking (button live for retry)', async () => {
    checkMock.mockRejectedValue(new Error('feed down42'));
    await renderSettings();
    await act(async () => { fireEvent.click(checkBtn()); });
    await vi.waitFor(() => expect(statusText()).toBe('feed down42'));
    expect(getSettingsBusyState().checking).toBe(false);
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(false);
  });

  it('round-42 #96: non-Error rejection — a string rejection is String()-ified into the status (not swallowed, not "[object Object]")', async () => {
    checkMock.mockRejectedValue('plain string failure42');
    await renderSettings();
    await act(async () => { fireEvent.click(checkBtn()); });
    await vi.waitFor(() => expect(statusText()).toBe('plain string failure42'));
    expect(getSettingsBusyState().checking).toBe(false);
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(false);
  });

  it('round-42 #96: install rejection — error message publishes AND progress clears (progress text gone, Install re-enabled)', async () => {
    availableMock.mockReturnValue(FAKE_UPDATE);
    let rejectInstall!: (e: unknown) => void;
    const installGate = new Promise<void>((_resolve, reject) => { rejectInstall = reject; });
    let progressCb: ((downloaded: number, total: number | null) => void) | null = null;
    installMock.mockImplementation(((cb: (downloaded: number, total: number | null) => void) => {
      progressCb = cb;
      return installGate;
    }) as never);
    await renderSettings();
    const installBtn = () => screen.getByRole('button', { name: /Install 9\.9\.9/ }) as HTMLButtonElement;
    await act(async () => { fireEvent.click(installBtn()); });
    expect(installMock).toHaveBeenCalledTimes(1);
    expect(typeof progressCb).toBe('function');
    // Progress lands mid-install: percentage text + Install disabled.
    await act(async () => { progressCb!(524288, 1048576); });
    expect(screen.getByText('50% downloaded')).toBeTruthy();
    expect(installBtn().disabled).toBe(true);
    expect(getSettingsBusyState().progress).toEqual({ downloaded: 524288, total: 1048576 });
    // Reject the install: message publishes, progress CLEARS (text gone,
    // registry null), and Install re-enables for a retry.
    await act(async () => { rejectInstall(new Error('install exploded42')); });
    await vi.waitFor(() => expect(statusText()).toBe('install exploded42'));
    expect(getSettingsBusyState().progress).toBeNull();
    expect(screen.queryByText(/downloaded/)).toBeNull();
    expect(installBtn().disabled).toBe(false);
  });

  it('round-54 #96: HOSTILE progress values render clamped/guarded — NaN/Infinity/negative/string downloaded reads as 0, downloaded>total clamps to 100%, non-finite/zero total falls back to the KB line; never NaN%/Infinity% and never a throw', async () => {
    availableMock.mockReturnValue(FAKE_UPDATE);
    let progressCb: ((downloaded: number, total: number | null) => void) | null = null;
    let releaseInstall!: () => void;
    const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
    installMock.mockImplementation(((cb: (downloaded: number, total: number | null) => void) => {
      progressCb = cb;
      return installGate;
    }) as never);
    await renderSettings();
    const installBtn = () => screen.getByRole('button', { name: /Install 9\.9\.9/ }) as HTMLButtonElement;
    await act(async () => { fireEvent.click(installBtn()); });
    expect(typeof progressCb).toBe('function');
    const fire = async (downloaded: unknown, total: unknown) => {
      await act(async () => { (progressCb as unknown as (d: unknown, t: unknown) => void)(downloaded, total); });
    };
    const rendered = () => {
      const el = document.querySelector('[role="status"]');
      void el;
      return Array.from(document.querySelectorAll('span,div')).map((n) => n.textContent ?? '').find((t) => /downloaded/.test(t) && t.length < 40) ?? null;
    };
    try {
      // NaN downloaded → 0% (finite guard), total sane.
      await fire(Number.NaN, 100);
      expect(screen.getByText('0% downloaded')).toBeTruthy();
      // downloaded > total → clamped 100%.
      await fire(250, 100);
      expect(screen.getByText('100% downloaded')).toBeTruthy();
      // Negative downloaded → 0%.
      await fire(-50, 100);
      expect(screen.getByText('0% downloaded')).toBeTruthy();
      // Infinity downloaded → guarded to 0% (never Infinity%).
      await fire(Number.POSITIVE_INFINITY, 100);
      expect(screen.getByText('0% downloaded')).toBeTruthy();
      // String downloaded → 0% (non-number guarded, never throws).
      await fire('lots', 100);
      expect(screen.getByText('0% downloaded')).toBeTruthy();
      // Non-finite total → KB fallback line (never NaN KB / Infinity%).
      await fire(2048, Number.POSITIVE_INFINITY);
      expect(screen.getByText('2 KB downloaded')).toBeTruthy();
      // Zero total → KB fallback.
      await fire(2048, 0);
      expect(screen.getByText('2 KB downloaded')).toBeTruthy();
      // NaN total → KB fallback.
      await fire(2048, Number.NaN);
      expect(screen.getByText('2 KB downloaded')).toBeTruthy();
      // Sane value still renders exactly after the hostile run.
      await fire(512, 1024);
      expect(screen.getByText('50% downloaded')).toBeTruthy();
      expect(rendered()).not.toMatch(/NaN|Infinity/);
    } finally {
      await act(async () => { releaseInstall(); });
    }
    await vi.waitFor(() => expect(getSettingsBusyState().progress).toBeNull());
  });

  it('round-55 #96: HOSTILE progress KB/total twins — negative and string totals fall back to the KB line, null/object downloaded reads as 0, and KB values round (1536→2 KB, 512→1 KB, negative→0 KB); never NaN/Infinity text', async () => {
    availableMock.mockReturnValue(FAKE_UPDATE);
    let progressCb: ((downloaded: number, total: number | null) => void) | null = null;
    let releaseInstall!: () => void;
    const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
    installMock.mockImplementation(((cb: (downloaded: number, total: number | null) => void) => {
      progressCb = cb;
      return installGate;
    }) as never);
    await renderSettings();
    const installBtn = () => screen.getByRole('button', { name: /Install 9\.9\.9/ }) as HTMLButtonElement;
    await act(async () => { fireEvent.click(installBtn()); });
    expect(typeof progressCb).toBe('function');
    const fire = async (downloaded: unknown, total: unknown) => {
      await act(async () => { (progressCb as unknown as (d: unknown, t: unknown) => void)(downloaded, total); });
    };
    try {
      // Negative total → KB fallback.
      await fire(2048, -100);
      expect(screen.getByText('2 KB downloaded')).toBeTruthy();
      // String total → KB fallback (non-number total sanitizes to null).
      await fire(2048, '100');
      expect(screen.getByText('2 KB downloaded')).toBeTruthy();
      // Null total → KB fallback (the documented unknown-total shape).
      await fire(2048, null);
      expect(screen.getByText('2 KB downloaded')).toBeTruthy();
      // KB rounding: 1536 B = 1.5 KB → 2 KB; 512 B = 0.5 KB → 1 KB.
      await fire(1536, null);
      expect(screen.getByText('2 KB downloaded')).toBeTruthy();
      await fire(512, null);
      expect(screen.getByText('1 KB downloaded')).toBeTruthy();
      // Negative downloaded in KB mode → clamped 0 KB (never "-0 KB"/negative).
      await fire(-50, null);
      expect(screen.getByText('0 KB downloaded')).toBeTruthy();
      // Null/object downloaded with a sane total → 0%.
      await fire(null, 100);
      expect(screen.getByText('0% downloaded')).toBeTruthy();
      await fire({}, 100);
      expect(screen.getByText('0% downloaded')).toBeTruthy();
      await fire(undefined, 100);
      expect(screen.getByText('0% downloaded')).toBeTruthy();
      // Sane percent still exact after the hostile run.
      await fire(250, 1000);
      expect(screen.getByText('25% downloaded')).toBeTruthy();
    } finally {
      await act(async () => { releaseInstall(); });
    }
    await vi.waitFor(() => expect(getSettingsBusyState().progress).toBeNull());
  });

  it('round-42 #96: subscription callback capture — found flow asserts Install button, notes <pre>, progress percentage + KB subtitle, and null clears both', async () => {
    let captured: ((u: unknown) => void) | null = null;
    onUpdateChangeMock.mockImplementation(((fn: (u: unknown) => void) => {
      captured = fn;
      return () => {};
    }) as never);
    availableMock.mockReturnValue(null);
    let progressCb: ((downloaded: number, total: number | null) => void) | null = null;
    let releaseInstall!: () => void;
    const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
    installMock.mockImplementation(((cb: (downloaded: number, total: number | null) => void) => {
      progressCb = cb;
      return installGate;
    }) as never);
    await renderSettings();
    expect(captured).toBeTypeOf('function');
    expect(screen.queryByRole('button', { name: /Install 9\.9\.9/ })).toBeNull();
    // Found flow via the CAPTURED subscription callback (the service's
    // notify path): Install button + release notes appear.
    const found = { version: '5.5.5', currentVersion: '1.0.0', date: '2025-01-02T00:00:00Z', notes: 'Shiny notes42' };
    await act(async () => { captured!(found); });
    const installBtn = screen.getByRole('button', { name: /Install 5\.5\.5/ }) as HTMLButtonElement;
    expect(installBtn.textContent).toContain('Install 5.5.5');
    expect(screen.getByText('Shiny notes42')).toBeTruthy();
    // Install through the view: progress callback drives % then KB lines.
    await act(async () => { fireEvent.click(installBtn); });
    expect(installMock).toHaveBeenCalledTimes(1);
    await act(async () => { progressCb!(512, 1024); });
    expect(screen.getByText('50% downloaded')).toBeTruthy();
    await act(async () => { progressCb!(2048, null); });
    expect(screen.getByText('2 KB downloaded')).toBeTruthy();
    await act(async () => { releaseInstall(); });
    await vi.waitFor(() => expect(getSettingsBusyState().progress).toBeNull());
    // Null notification clears the offer (button + notes gone).
    await act(async () => { captured!(null); });
    expect(screen.queryByRole('button', { name: /Install 5\.5\.5/ })).toBeNull();
    expect(screen.queryByText('Shiny notes42')).toBeNull();
  });

  it('round-42 #96: settle-focus recovery — focused Check regains focus after the check settles; an away move during the flight is not stolen back', async () => {
    let releaseCheck!: (found: unknown) => void;
    const checkGate = new Promise<unknown>((resolve) => { releaseCheck = resolve; });
    checkMock.mockImplementation(() => checkGate);
    await renderSettings();
    const btn = checkBtn() as HTMLButtonElement;
    await act(async () => { btn.focus(); });
    expect(document.activeElement).toBe(btn);
    await act(async () => { fireEvent.click(btn); });
    expect(btn.disabled).toBe(true); // checking disables the focused button
    await act(async () => { releaseCheck(null); });
    await vi.waitFor(() => expect(statusText()).toBe('You are on the latest version'));
    // Focus dropped to <body> while disabled; settle hands it back.
    await vi.waitFor(() => expect(document.activeElement).toBe(checkBtn()));
    expect(document.activeElement).not.toBe(document.body);
    // Away leg: focus explicitly moved outside the update buttons during
    // the flight — settle must NOT steal it back to Check.
    let release2!: (found: unknown) => void;
    const gate2 = new Promise<unknown>((resolve) => { release2 = resolve; });
    checkMock.mockImplementation(() => gate2);
    const btn2 = checkBtn() as HTMLButtonElement;
    await act(async () => { btn2.focus(); });
    await act(async () => { fireEvent.click(btn2); });
    const away = document.createElement('button');
    away.textContent = 'Away42';
    document.body.appendChild(away);
    try {
      await act(async () => { away.focus(); });
      expect(document.activeElement).toBe(away);
      await act(async () => { release2(null); });
      await vi.waitFor(() => expect(statusText()).toBe('You are on the latest version'));
      await act(async () => {});
      expect(document.activeElement).toBe(away); // not stolen back
    } finally {
      away.remove();
    }
  });

  it('round-42 #96: settle-focus recovery (install) — focused Install regains focus when the install settles and progress clears', async () => {
    availableMock.mockReturnValue(FAKE_UPDATE);
    let releaseInstall!: () => void;
    const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
    installMock.mockImplementation(() => installGate);
    await renderSettings();
    const installBtn = () => screen.getByRole('button', { name: /Install 9\.9\.9/ }) as HTMLButtonElement;
    await act(async () => { installBtn().focus(); });
    expect(document.activeElement).toBe(installBtn());
    await act(async () => { fireEvent.click(installBtn()); });
    expect(installBtn().disabled).toBe(true); // installing/progress gate
    await act(async () => { releaseInstall(); });
    await vi.waitFor(() => expect(installBtn().disabled).toBe(false));
    await vi.waitFor(() => expect(document.activeElement).toBe(installBtn()));
  });

  it('round-50 #96: AWAY-MID-INSTALL focus — focus moved outside the update buttons DURING the install flight is NOT stolen back at settle (install twin of the check away leg); progress/busy still clear', async () => {
    availableMock.mockReturnValue(FAKE_UPDATE);
    let releaseInstall!: () => void;
    const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
    installMock.mockImplementation(() => installGate);
    await renderSettings();
    const installBtn = () => screen.getByRole('button', { name: /Install 9\.9\.9/ }) as HTMLButtonElement;
    await act(async () => { installBtn().focus(); });
    expect(document.activeElement).toBe(installBtn());
    await act(async () => { fireEvent.click(installBtn()); });
    expect(installBtn().disabled).toBe(true); // installing gate drops focus
    const away = document.createElement('button');
    away.textContent = 'Away96';
    document.body.appendChild(away);
    try {
      await act(async () => { away.focus(); });
      expect(document.activeElement).toBe(away);
      await act(async () => { releaseInstall(); });
      await vi.waitFor(() => expect(getSettingsBusyState().installing).toBe(false));
      await vi.waitFor(() => expect(getSettingsBusyState().progress).toBeNull());
      await act(async () => {});
      expect(document.activeElement).toBe(away); // settle did not steal focus back to Install
      expect(installBtn().disabled).toBe(false);
    } finally {
      away.remove();
    }
  });

  it('round-51 #96: REJECTION-phase install focus (away twin) — focus moved outside DURING a REJECTING install is NOT stolen back at settle; busy/progress still clear and the error status lands', async () => {
    availableMock.mockReturnValue(FAKE_UPDATE);
    let rejectInstall!: (e: Error) => void;
    const installGate = new Promise<void>((_resolve, reject) => { rejectInstall = reject; });
    installMock.mockImplementation(() => installGate);
    await renderSettings();
    const installBtn = () => screen.getByRole('button', { name: /Install 9\.9\.9/ }) as HTMLButtonElement;
    await act(async () => { installBtn().focus(); });
    await act(async () => { fireEvent.click(installBtn()); });
    expect(installBtn().disabled).toBe(true);
    const away = document.createElement('button');
    away.textContent = 'Away96r';
    document.body.appendChild(away);
    try {
      await act(async () => { away.focus(); });
      expect(document.activeElement).toBe(away);
      await act(async () => { rejectInstall(new Error('install exploded96r')); });
      await vi.waitFor(() => expect(getSettingsBusyState().installing).toBe(false));
      await vi.waitFor(() => expect(getSettingsBusyState().progress).toBeNull());
      await act(async () => {});
      expect(document.activeElement).toBe(away); // rejection settle did not steal focus
      expect(installBtn().disabled).toBe(false);
      expect(statusText()).toContain('install exploded96r');
    } finally {
      away.remove();
    }
  });

  it('round-51 #96: REJECTION-phase focus restore — with focus STAYING on Install, a REJECTING install settle restores focus to the Install button (same settle effect as resolve); and a REJECTING check with an away move likewise never steals', async () => {
    availableMock.mockReturnValue(FAKE_UPDATE);
    let rejectInstall!: (e: Error) => void;
    const installGate = new Promise<void>((_resolve, reject) => { rejectInstall = reject; });
    installMock.mockImplementation(() => installGate);
    await renderSettings();
    const installBtn = () => screen.getByRole('button', { name: /Install 9\.9\.9/ }) as HTMLButtonElement;
    await act(async () => { installBtn().focus(); });
    await act(async () => { fireEvent.click(installBtn()); });
    expect(installBtn().disabled).toBe(true);
    // Replay the real-browser disable focus-drop (jsdom keeps focus on a
    // just-disabled button; temporarily un-disabling lets blur() run).
    document.body.tabIndex = -1;
    await act(async () => {
      installBtn().removeAttribute('disabled');
      installBtn().blur();
      installBtn().setAttribute('disabled', '');
    });
    expect(document.activeElement).toBe(document.body); // disable dropped it
    await act(async () => { rejectInstall(new Error('install exploded96r2')); });
    await vi.waitFor(() => expect(installBtn().disabled).toBe(false));
    await vi.waitFor(() => expect(document.activeElement).toBe(installBtn())); // restored on rejection settle
    expect(statusText()).toContain('install exploded96r2');
    document.body.removeAttribute('tabindex');
    cleanup();
    // Check rejection + away: no steal back to Check.
    let rejectCheck!: (e: Error) => void;
    const checkGate = new Promise<unknown>((_resolve, reject) => { rejectCheck = reject; });
    checkMock.mockImplementation(() => checkGate);
    await renderSettings();
    await act(async () => { checkBtn().focus(); });
    await act(async () => { fireEvent.click(checkBtn()); });
    const away = document.createElement('button');
    away.textContent = 'AwayCheck96r';
    document.body.appendChild(away);
    try {
      await act(async () => { away.focus(); });
      await act(async () => { rejectCheck(new Error('check exploded96r')); });
      await vi.waitFor(() => expect(getSettingsBusyState().checking).toBe(false));
      await act(async () => {});
      expect(document.activeElement).toBe(away);
    } finally {
      away.remove();
    }
  });

  it('round-43 #95: version subtitle wiring — the Settings heading subtitle renders the appVersion() value', async () => {
    appVersionMock.mockResolvedValue('2.3.4');
    await renderSettings();
    await vi.waitFor(() => expect(screen.getByText('TruongPaper v2.3.4')).toBeTruthy());
    expect(screen.getByRole('heading', { name: 'Settings' })).toBeTruthy();
  });

  it('round-43 #95: version rejection fallback — a rejecting appVersion() leaves the subtitle absent and the view fully functional', async () => {
    appVersionMock.mockRejectedValue(new Error('version probe down43'));
    await renderSettings();
    // No subtitle, but the Settings body (and its update controls) render.
    await vi.waitFor(() => expect(screen.getByRole('heading', { name: 'Settings' })).toBeTruthy());
    await act(async () => {});
    expect(screen.queryByText(/TruongPaper v/)).toBeNull();
    checkMock.mockResolvedValue(null);
    await act(async () => { fireEvent.click(checkBtn()); });
    await vi.waitFor(() => expect(statusText()).toBe('You are on the latest version'));
  });

  it('round-43 #96: onUpdateChange off() cleanup — unmount unsubscribes exactly once and a late callback is inert', async () => {
    const off = vi.fn();
    let captured: ((u: unknown) => void) | null = null;
    onUpdateChangeMock.mockImplementation(((fn: (u: unknown) => void) => {
      captured = fn;
      return off;
    }) as never);
    await renderSettings();
    expect(captured).toBeTypeOf('function');
    expect(off).not.toHaveBeenCalled();
    cleanup();
    expect(off).toHaveBeenCalledTimes(1);
    // A late service notification after unmount must not throw (the
    // setUpdate target is gone) nor resurrect the offer.
    expect(() => (captured as unknown as (u: unknown) => void)(FAKE_UPDATE)).not.toThrow();
    expect(screen.queryByRole('button', { name: /Install 9\.9\.9/ })).toBeNull();
  });

  it('round-47 #96: AWAY-MID-INSTALL settle — navigating away (unmount) during install: the settle still clears the shared busy registry (resolve AND reject phases), and a remount shows clean enabled controls with the settled message', async () => {
    availableMock.mockReturnValue(FAKE_UPDATE);
    const installBtn = () => screen.getByRole('button', { name: /Install 9\.9\.9/ }) as HTMLButtonElement;
    // Phase A — RESOLVE while away.
    {
      let releaseInstall!: () => void;
      const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
      installMock.mockImplementation((async (onProgress: (d: number, t: number | null) => void) => {
        onProgress(40, 100);
        await installGate;
      }) as never);
      await renderSettings();
      await act(async () => { fireEvent.click(installBtn()); });
      expect(installMock).toHaveBeenCalledTimes(1);
      expect(getSettingsBusyState().installing).toBe(true);
      expect(getSettingsBusyState().progress).toEqual({ downloaded: 40, total: 100 });
      expect(statusText()).toBe('Downloading update…');
      // Navigate away mid-install: the view unmounts, the install flight
      // (module-level service) keeps running against the shared registry.
      cleanup();
      expect(screen.queryByRole('button', { name: /Install 9\.9\.9/ })).toBeNull();
      await act(async () => { releaseInstall(); });
      await vi.waitFor(() => expect(getSettingsBusyState().installing).toBe(false));
      expect(getSettingsBusyState().progress).toBeNull();
      expect(getSettingsBusyState().checking).toBe(false);
      // Remount: clean controls — Install enabled (no stale progress/
      // installing gate stranding the button disabled).
      await renderSettings();
      expect(installBtn().disabled).toBe(false);
      expect((checkBtn() as HTMLButtonElement).disabled).toBe(false);
      cleanup();
    }
    // Phase B — REJECT while away: the error message lands in the shared
    // registry and is what the remounted view shows; busy flags clear.
    {
      let rejectInstall!: (error: Error) => void;
      const installGate = new Promise<void>((_resolve, reject) => { rejectInstall = reject; });
      installMock.mockImplementation((async (onProgress: (d: number, t: number | null) => void) => {
        onProgress(10, 100);
        await installGate;
      }) as never);
      const callsBefore = installMock.mock.calls.length;
      await renderSettings();
      await act(async () => { fireEvent.click(installBtn()); });
      expect(installMock).toHaveBeenCalledTimes(callsBefore + 1);
      expect(getSettingsBusyState().installing).toBe(true);
      cleanup(); // away mid-install again
      await act(async () => { rejectInstall(new Error('install exploded47')); });
      await vi.waitFor(() => expect(getSettingsBusyState().installing).toBe(false));
      expect(getSettingsBusyState().progress).toBeNull();
      expect(getSettingsBusyState().updateMsg).toContain('install exploded47');
      await renderSettings();
      expect(statusText()).toContain('install exploded47');
      expect(installBtn().disabled).toBe(false);
      expect((checkBtn() as HTMLButtonElement).disabled).toBe(false);
    }
  });

  it('round-48 #95: AWAY-MID-CHECK settle — navigating away (unmount) during a check: the settle still clears the shared checking flag (resolve AND reject phases), and a remount shows clean enabled controls with the settled message', async () => {
    // Phase A — RESOLVE while away.
    {
      let releaseCheck!: (found: unknown) => void;
      const checkGate = new Promise<unknown>((resolve) => { releaseCheck = resolve; });
      checkMock.mockImplementation(() => checkGate);
      await renderSettings();
      await act(async () => { fireEvent.click(checkBtn()); });
      expect(checkMock).toHaveBeenCalledTimes(1);
      expect(getSettingsBusyState().checking).toBe(true);
      expect(checkBtn().textContent).toContain('Checking…');
      cleanup(); // away mid-check: the view unmounts, the flight keeps running
      expect(screen.queryByRole('button', { name: /Check for Updates|Checking…/ })).toBeNull();
      await act(async () => { releaseCheck(null); });
      await vi.waitFor(() => expect(getSettingsBusyState().checking).toBe(false));
      // Remount: settled message from the shared registry, live controls.
      await renderSettings();
      expect(statusText()).toBe('You are on the latest version');
      expect((checkBtn() as HTMLButtonElement).disabled).toBe(false);
      expect(checkBtn().textContent).toContain('Check for Updates');
      cleanup();
    }
    // Phase B — REJECT while away: the error lands in the shared
    // registry and is what the remounted view shows; checking clears.
    {
      let rejectCheck!: (error: Error) => void;
      const checkGate = new Promise<unknown>((_resolve, reject) => { rejectCheck = reject; });
      checkMock.mockImplementation(() => checkGate);
      const callsBefore = checkMock.mock.calls.length;
      await renderSettings();
      await act(async () => { fireEvent.click(checkBtn()); });
      expect(checkMock.mock.calls.length).toBe(callsBefore + 1);
      expect(getSettingsBusyState().checking).toBe(true);
      cleanup(); // away mid-check again
      await act(async () => { rejectCheck(new Error('check exploded48')); });
      await vi.waitFor(() => expect(getSettingsBusyState().checking).toBe(false));
      expect(getSettingsBusyState().updateMsg).toContain('check exploded48');
      await renderSettings();
      expect(statusText()).toContain('check exploded48');
      expect((checkBtn() as HTMLButtonElement).disabled).toBe(false);
    }
  });

  it('round-48 #96: settle-focus jsdom DROP-REPLAY legs (Check + Install) — focus DROPPED to <body> mid-flight (the real-browser disable drop, replayed) is handed back on settle', async () => {
    const replayDropToBody = (btn: HTMLButtonElement) => {
      // jsdom keeps focus on the now-disabled button and blur() on a
      // disabled element is a no-op: temporarily un-disable to blur
      // (the gpuPicker/localImport replay pattern), then restore.
      btn.removeAttribute('disabled');
      btn.blur();
      btn.setAttribute('disabled', '');
    };
    // Check phase: focused Check → click disables → drop to body →
    // settle replays focus to Check.
    {
      let releaseCheck!: (found: unknown) => void;
      const checkGate = new Promise<unknown>((resolve) => { releaseCheck = resolve; });
      checkMock.mockImplementation(() => checkGate);
      await renderSettings();
      const btn = checkBtn() as HTMLButtonElement;
      await act(async () => { btn.focus(); });
      expect(document.activeElement).toBe(btn);
      await act(async () => { fireEvent.click(btn); });
      expect(btn.disabled).toBe(true);
      await act(async () => { replayDropToBody(btn); });
      expect(document.activeElement).toBe(document.body); // drop precondition
      await act(async () => { releaseCheck(null); });
      await vi.waitFor(() => expect(statusText()).toBe('You are on the latest version'));
      await vi.waitFor(() => expect(document.activeElement).toBe(checkBtn()));
      expect(document.activeElement).not.toBe(document.body);
      cleanup();
    }
    // Install phase: focused Install → click disables → drop to
    // body → settle (installing+progress clear) replays to Install.
    {
      availableMock.mockReturnValue(FAKE_UPDATE);
      let releaseInstall!: () => void;
      const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
      installMock.mockImplementation(() => installGate);
      await renderSettings();
      const installBtn = () => screen.getByRole('button', { name: /Install 9\.9\.9/ }) as HTMLButtonElement;
      await act(async () => { installBtn().focus(); });
      expect(document.activeElement).toBe(installBtn());
      await act(async () => { fireEvent.click(installBtn()); });
      expect(installBtn().disabled).toBe(true);
      await act(async () => { replayDropToBody(installBtn()); });
      expect(document.activeElement).toBe(document.body);
      await act(async () => { releaseInstall(); });
      await vi.waitFor(() => expect(installBtn().disabled).toBe(false));
      await vi.waitFor(() => expect(document.activeElement).toBe(installBtn()));
      expect(document.activeElement).not.toBe(document.body);
    }
  });
});

describe('round-52 #95 updatesUi legs', () => {
  it('round-52 #95: REJECTING check with focus STAYING on Check restores focus to the Check button at settle (the focused twin of the round-51 away leg)', async () => {
    let rejectCheck!: (e: Error) => void;
    const checkGate = new Promise<unknown>((_resolve, reject) => { rejectCheck = reject; });
    checkMock.mockImplementation(() => checkGate);
    await renderSettings();
    await act(async () => { checkBtn().focus(); });
    expect(document.activeElement).toBe(checkBtn());
    await act(async () => { fireEvent.click(checkBtn()); });
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(true);
    // Replay the real-browser disable focus-drop (jsdom keeps focus on
    // a just-disabled button; temporarily un-disabling lets blur() run).
    document.body.tabIndex = -1;
    try {
      await act(async () => {
        checkBtn().removeAttribute('disabled');
        checkBtn().blur();
        checkBtn().setAttribute('disabled', '');
      });
      expect(document.activeElement).toBe(document.body); // disable dropped it
      await act(async () => { rejectCheck(new Error('check exploded52')); });
      await vi.waitFor(() => expect(getSettingsBusyState().checking).toBe(false));
      // Focus stayed on Check through the flight: the rejection settle
      // restores it to the (re-enabled) Check button, error status shown.
      await vi.waitFor(() => expect(document.activeElement).toBe(checkBtn()));
      expect((checkBtn() as HTMLButtonElement).disabled).toBe(false);
      expect(statusText()).toContain('check exploded52');
    } finally {
      document.body.removeAttribute('tabindex');
    }
  });

  it('round-53 #96: downloadingMissing HOLD — both Check and Install are disabled and their clicks refused (no check/install calls) while a download-missing batch holds; clearing the hold re-enables both and they run', async () => {
    availableMock.mockReturnValue(FAKE_UPDATE);
    checkMock.mockResolvedValue(null);
    await renderSettings();
    const installBtn = () => screen.getByRole('button', { name: /Install 9\.9\.9/ }) as HTMLButtonElement;
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(false);
    expect(installBtn().disabled).toBe(false);
    await act(async () => { setSettingsBusy({ downloadingMissing: true }); });
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(true);
    expect(installBtn().disabled).toBe(true);
    await act(async () => { fireEvent.click(checkBtn()); });
    await act(async () => { fireEvent.click(installBtn()); });
    await act(async () => {});
    expect(checkMock).not.toHaveBeenCalled();
    expect(installMock).not.toHaveBeenCalled();
    await act(async () => { setSettingsBusy({ downloadingMissing: false }); });
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(false);
    expect(installBtn().disabled).toBe(false);
    await act(async () => { fireEvent.click(checkBtn()); });
    expect(checkMock).toHaveBeenCalledTimes(1);
    await act(async () => { fireEvent.click(installBtn()); });
    expect(installMock).toHaveBeenCalledTimes(1);
  });

  it('round-53 #96: savingCount HOLD — an ordinary settings save in flight disables INSTALL only (Check stays live and runs); clearing the count re-enables Install and it runs', async () => {
    availableMock.mockReturnValue(FAKE_UPDATE);
    checkMock.mockResolvedValue(null);
    await renderSettings();
    const installBtn = () => screen.getByRole('button', { name: /Install 9\.9\.9/ }) as HTMLButtonElement;
    await act(async () => { setSettingsBusy({ savingCount: 1 }); });
    // Asymmetry pinned: savingCount gates Install (rendered + handler)
    // but does NOT gate Check (neither rendered nor runCheck's live gate).
    expect(installBtn().disabled).toBe(true);
    expect((checkBtn() as HTMLButtonElement).disabled).toBe(false);
    await act(async () => { fireEvent.click(installBtn()); });
    await act(async () => {});
    expect(installMock).not.toHaveBeenCalled();
    await act(async () => { fireEvent.click(checkBtn()); });
    expect(checkMock).toHaveBeenCalledTimes(1); // Check runs during the save hold
    await vi.waitFor(() => expect(statusText()).toBe('You are on the latest version'));
    await act(async () => { setSettingsBusy({ savingCount: 0 }); });
    expect(installBtn().disabled).toBe(false);
    await act(async () => { fireEvent.click(installBtn()); });
    expect(installMock).toHaveBeenCalledTimes(1);
  });
});

describe('round-56 #96 same-tick double Check/Install', () => {
  it('same-tick DOUBLE Check: two activations in ONE tick (rendered Checking… flag cannot have updated between them) start exactly ONE check; after it settles a fresh click checks again', async () => {
    let releaseCheck!: (v: unknown) => void;
    const checkGate = new Promise<unknown>((resolve) => { releaseCheck = resolve; });
    checkMock.mockImplementation(() => checkGate);
    await renderSettings();
    await act(async () => {
      fireEvent.click(checkBtn());
      fireEvent.click(checkBtn());
    });
    expect(checkMock).toHaveBeenCalledTimes(1); // live gate refuses the twin
    await act(async () => { releaseCheck(null); });
    await vi.waitFor(() => expect(statusText()).toBe('You are on the latest version'));
    checkMock.mockResolvedValue(null);
    await act(async () => { fireEvent.click(checkBtn()); });
    expect(checkMock).toHaveBeenCalledTimes(2);
  });

  it('same-tick DOUBLE Install: two activations in ONE tick start exactly ONE install; the second click is refused by the live installing gate', async () => {
    availableMock.mockReturnValue(FAKE_UPDATE);
    let releaseInstall!: () => void;
    const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
    installMock.mockImplementation(() => installGate);
    await renderSettings();
    const installBtn = () => screen.getByRole('button', { name: /Install 9\.9\.9/ });
    await act(async () => {
      fireEvent.click(installBtn());
      fireEvent.click(installBtn());
    });
    expect(installMock).toHaveBeenCalledTimes(1);
    await act(async () => { releaseInstall(); });
    await act(async () => {});
    expect(installMock).toHaveBeenCalledTimes(1);
  });
});
