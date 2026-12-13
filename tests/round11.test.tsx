// @vitest-environment jsdom
// tests/round11.test.tsx — modal focus hook, Steam sign-in form, playlist export, preset errors.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import React, { useRef } from 'react';

const defaultInvoke = async (cmd: string, _args?: unknown): Promise<unknown> =>
  cmd === 'steam_login_credentials' ? new Promise(() => {}) : null;
const invokeMock = vi.fn(defaultInvoke);
const defaultSave = async (_opts: unknown): Promise<string | null> => '/tmp/playlists.json';
const saveMock = vi.fn(defaultSave);
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
  convertFileSrc: (p: string) => p,
}));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}), emit: vi.fn(async () => undefined) }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ save: (opts: unknown) => saveMock(opts), open: vi.fn() }));

import { useModalFocus } from '../src/lib/useModalFocus';
import { SteamAuthModal } from '../src/components/SteamAuthModal';
import { PresetBar } from '../src/components/PresetBar';
import { PlaylistsView } from '../src/components/views/PlaylistsView';
import { useAppStore } from '../src/store/useAppStore';
import { useFeedback } from '../src/store/feedback';

const initial = useAppStore.getState();

beforeEach(() => {
  // mockReset (not mockClear): a test's mockImplementation replacement must
  // not leak into later tests — reset removes it, then the default
  // implementation is restored explicitly.
  invokeMock.mockReset();
  invokeMock.mockImplementation(defaultInvoke);
  // Round-35: mockReset (not mockClear) for saveMock too — mockClear keeps
  // queued mockResolvedValueOnce/mockImplementationOnce entries, so a Once
  // impl armed by a failed/cancelled test would leak into the next one.
  // Reset drops them; the default implementation is restored explicitly
  // (mirrors the invokeMock pattern above).
  saveMock.mockReset();
  saveMock.mockImplementation(defaultSave);
  useAppStore.setState(initial, true);
  // Round-40 #41: confirm + confirmQueue reset too (mirrors the
  // improvements/views/libraryDownloads harness resets) — a queued
  // confirm left by a prior test would orphan-promote into the next.
  useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
});
afterEach(() => cleanup());

const Harness: React.FC<{ onClose: () => void }> = ({ onClose }) => {
  const ref = useRef<HTMLDivElement>(null);
  useModalFocus(true, ref, onClose);
  return (
    <div>
      <button type="button">outside</button>
      <div ref={ref} role="dialog">
        <button type="button">first</button>
        <button type="button">last</button>
      </div>
    </div>
  );
};

describe('useModalFocus', () => {
  it('focuses the first control, wraps Tab, closes on Escape', () => {
    const onClose = vi.fn();
    render(<Harness onClose={onClose} />);
    const first = screen.getByText('first');
    const last = screen.getByText('last');
    expect(document.activeElement).toBe(first);
    // Round-32: a NON-EDGE Tab is not claimed by the hook (no wrap
    // needed, so no preventDefault — fireEvent returns true when the
    // default was NOT prevented): Tab from the first control and
    // Shift+Tab from the last must both pass through to the browser's
    // own tab order. A handler that preventDefaults every Tab would
    // still pass the wrap asserts below.
    expect(fireEvent.keyDown(document, { key: 'Tab' })).toBe(true);
    last.focus();
    expect(fireEvent.keyDown(document, { key: 'Tab', shiftKey: true })).toBe(true);
    // Edge wraps ARE claimed (preventDefault → fireEvent false).
    last.focus();
    expect(fireEvent.keyDown(document, { key: 'Tab' })).toBe(false);
    expect(document.activeElement).toBe(first);
    expect(fireEvent.keyDown(document, { key: 'Tab', shiftKey: true })).toBe(false);
    expect(document.activeElement).toBe(last);
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});

describe('Steam sign-in form', () => {
  const openPasswordTab = async () => {
    await act(async () => { useAppStore.setState({ authModalOpen: true }); render(<SteamAuthModal />); });
    fireEvent.click(screen.getByRole('button', { name: 'Username and code' }));
  };

  it('labels its fields and clears the password after submit', async () => {
    await openPasswordTab();
    const user = screen.getByLabelText('Steam username') as HTMLInputElement;
    const pass = screen.getByLabelText('Steam password') as HTMLInputElement;
    expect(user.autocomplete).toBe('username');
    expect(pass.autocomplete).toBe('current-password');
    fireEvent.change(user, { target: { value: 'ian' } });
    fireEvent.change(pass, { target: { value: 'secret' } });
    await act(async () => { fireEvent.submit(pass.closest('form')!); });
    expect(invokeMock).toHaveBeenCalledWith('steam_login_credentials', { username: 'ian', password: 'secret' });
    expect(pass.value).toBe('');
  });

  it('disables the form and shows progress while signing in', async () => {
    await openPasswordTab();
    const user = screen.getByLabelText('Steam username') as HTMLInputElement;
    const pass = screen.getByLabelText('Steam password') as HTMLInputElement;
    fireEvent.change(user, { target: { value: 'ian' } });
    fireEvent.change(pass, { target: { value: 'secret' } });
    // Drive the real submit: steam_login_credentials stays pending (the mock
    // never resolves it), so the store is left in its signing-in state with
    // no state injected by the test.
    await act(async () => { fireEvent.submit(pass.closest('form')!); });
    expect(invokeMock).toHaveBeenCalledWith('steam_login_credentials', { username: 'ian', password: 'secret' });
    expect(useAppStore.getState().steamSigningIn).toBe(true);
    expect(user.disabled).toBe(true);
    // The password field is disabled too while signing in (not just username).
    expect(pass.disabled).toBe(true);
    const button = screen.getByRole('button', { name: 'Signing in…' }) as HTMLButtonElement;
    expect(button.disabled).toBe(true);
    // Round-32: BOTH auth tabs are disabled mid-sign-in too — switching
    // tab mid-flight would strand the attempt's 2FA/QR state.
    expect((screen.getByRole('button', { name: 'Steam app (QR)' }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Username and code' }) as HTMLButtonElement).disabled).toBe(true);
  });

  it('forgets typed values when the window closes', async () => {
    await openPasswordTab();
    fireEvent.change(screen.getByLabelText('Steam username'), { target: { value: 'ian' } });
    fireEvent.change(screen.getByLabelText('Steam password'), { target: { value: 'secret' } });
    expect((screen.getByLabelText('Steam password') as HTMLInputElement).value).toBe('secret');
    await act(async () => { useAppStore.setState({ authModalOpen: false }); });
    await act(async () => { useAppStore.setState({ authModalOpen: true }); });
    fireEvent.click(screen.getByRole('button', { name: 'Username and code' }));
    // BOTH fields are forgotten on close — username and password alike.
    expect((screen.getByLabelText('Steam username') as HTMLInputElement).value).toBe('');
    expect((screen.getByLabelText('Steam password') as HTMLInputElement).value).toBe('');
  });
});

describe('PresetBar', () => {
  it('shows the exact failure message and rolls the selection back to the last applied preset', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset' && (args as { presetId: string }).presetId === 'p2') throw new Error('gone');
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    // Apply Night successfully first, so it becomes the rollback target.
    fireEvent.click(combo());
    await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Night/ })); });
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    // Now Day fails: exact error toast text, and the selection rolls back
    // to Night (the last preset that actually applied), not to Day or empty.
    fireEvent.click(combo());
    await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Day/ })); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message))
      .toEqual(['Could not apply the preset: gone']);
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    expect(combo().textContent).not.toContain('Day');
  });

  it('round-38 slice94 #1: same-preset rollback (target===failingId) — clears to placeholder, nonce-REMOUNTS the Dropdown, refocuses the remounted trigger, and allows re-pick', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    // Night's applies: 1st succeeds (becomes the last-applied target),
    // 2nd (the re-pick after clearing) FAILS, 3rd (re-pick after the
    // rollback remount) succeeds.
    const appliedIds: string[] = [];
    let nightCalls = 0;
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p1') {
          nightCalls += 1;
          if (nightCalls === 2) throw new Error('gone again');
        }
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    const choose = async (name: RegExp) => {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
    };
    // Apply Night successfully: appliedId = p1 (the future rollback target).
    await choose(/Night/);
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    expect(appliedIds).toEqual(['p1']);
    // Clear the selection back to the placeholder (appliedId stays p1),
    // then FOCUS the trigger before the failing re-pick — the rollback
    // refocus keys off the trigger having held focus.
    await choose(/Choose a preset/);
    await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
    const triggerBefore = combo() as HTMLElement;
    await act(async () => { triggerBefore.focus(); });
    expect(document.activeElement).toBe(triggerBefore);
    // Re-pick Night: this apply FAILS with target (p1) === failingId (p1).
    await choose(/Night/);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message))
      .toEqual(['Could not apply the preset: gone again']);
    // target===failing rollback: selection CLEARED to the placeholder
    // (not left on Night — an unchanged controlled value would suppress
    // the re-pick), the Dropdown REMOUNTED under its new nonce key
    // (a fresh trigger DOM node), and focus handed to that remounted
    // trigger instead of stranding on <body>.
    await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
    expect(combo().textContent).not.toContain('Preset: Night');
    const triggerAfter = combo() as HTMLElement;
    expect(triggerAfter).not.toBe(triggerBefore);
    await waitFor(() => expect(document.activeElement).toBe(triggerAfter));
    expect(appliedIds).toEqual(['p1', 'p1']);
    // The remount left the same preset RE-PICKABLE: picking Night again
    // fires a fresh apply (3rd, succeeds) instead of being suppressed.
    await choose(/Night/);
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    expect(appliedIds).toEqual(['p1', 'p1', 'p1']);
  });

  it('round-39 #18a: same-preset rollback QUEUED-PICK operand isolated — queued Day pick fails target===failing; refocus keys ONLY off presetQueuedPickRef (trigger record cleared by an away focus+blur)', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let dayCalls = 0;
    let releaseNight!: () => void;
    const nightGate = new Promise<void>((resolve) => { releaseNight = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p2') {
          dayCalls += 1;
          if (dayCalls === 2) throw new Error('day gone again');
        }
        if (presetId === 'p1') { await nightGate; throw new Error('night gone queued-leg'); }
      }
      return null;
    });
    const awayBtn = document.createElement('button');
    awayBtn.textContent = 'away39a';
    document.body.appendChild(awayBtn);
    try {
      render(<PresetBar wallpaperId="workshop:1" />);
      const combo = () => screen.getByRole('combobox', { name: 'Preset' });
      const choose = async (name: RegExp) => {
        fireEvent.click(combo());
        await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
      };
      // Day applies successfully: appliedId = p2 (the future rollback target).
      await choose(/Day/);
      await waitFor(() => expect(combo().textContent).toContain('Preset: Day'));
      expect(appliedIds).toEqual(['p2']);
      // Night starts and stays gated in flight…
      await choose(/Night/);
      await waitFor(() => expect(appliedIds).toEqual(['p2', 'p1']));
      // …and Day is QUEUED behind it (applyPending > 0 at choice →
      // presetQueuedPickRef set). Day's task has not invoked yet.
      await choose(/Day/);
      await waitFor(() => expect(combo().textContent).toContain('Preset: Day'));
      expect(appliedIds).toEqual(['p2', 'p1']);
      const triggerBefore = combo() as HTMLElement;
      // OPERAND ISOLATION: move focus AWAY (clears presetTriggerFocusedRef
      // via the outside-focusin handler) and blur to <body> (activeNow is
      // no longer the trigger). The queued-pick record is the ONLY
      // remaining triggerFocused operand at rollback time.
      await act(async () => { awayBtn.focus(); });
      expect(document.activeElement).toBe(awayBtn);
      await act(async () => { awayBtn.blur(); });
      expect(document.activeElement).toBe(document.body);
      // Night's gated apply now FAILS — superseded by the queued Day
      // pick, so it stays silent (no toast, no rollback, appliedId
      // untouched). The queued Day apply then runs and FAILS with
      // target (p2) === failing (p2): same-preset rollback.
      releaseNight();
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
      expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message))
        .toEqual(['Could not apply the preset: day gone again']);
      expect(appliedIds).toEqual(['p2', 'p1', 'p2']);
      await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
      const triggerAfter = combo() as HTMLElement;
      expect(triggerAfter).not.toBe(triggerBefore);
      // Refocused ONLY via the queued-pick operand (settle path wanted
      // was cleared by the away focus; activeNow was <body>, not the
      // trigger): deleting `|| presetQueuedPickRef` strands focus on
      // <body> and fails here.
      await waitFor(() => expect(document.activeElement).toBe(triggerAfter));
    } finally {
      awayBtn.remove();
    }
  });

  it('round-39 #18b: same-preset rollback TRIGGER-FOCUSED operand isolated — record survives a blur-to-body during the disabled window, settle refocus blocked by away tracking', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let nightCalls = 0;
    let releaseFail!: () => void;
    const failGate = new Promise<void>((resolve) => { releaseFail = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p1') {
          nightCalls += 1;
          if (nightCalls === 2) { await failGate; throw new Error('gone again isolated'); }
        }
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    const choose = async (name: RegExp) => {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
    };
    await choose(/Night/);
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    await choose(/Choose a preset/);
    await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
    // Re-pick Night: choose() refocuses the trigger (the
    // presetTriggerFocusedRef record sets) and the 2nd apply gates.
    // This pick was NOT queued (applyPending was 0 at choice), so
    // presetQueuedPickRef stays false — the trigger record is the only
    // would-be operand besides activeNow.
    await choose(/Night/);
    await waitFor(() => expect(appliedIds).toEqual(['p1', 'p1']));
    const triggerBefore = combo() as HTMLElement;
    // Isolate: blur the trigger to <body> DURING the disabled window
    // (the wrap's blur-capture early-returns while disabling, so the
    // record survives) — activeNow is <body>, not the trigger, at
    // rollback. A pointerdown away arms presetAwayRef, blocking the
    // GENERIC settle refocus so only the rollback nonce effect (keyed
    // off the trigger-focused record) can refocus.
    await act(async () => { triggerBefore.blur(); });
    expect(document.activeElement).toBe(document.body);
    fireEvent.pointerDown(document.body);
    releaseFail();
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message))
      .toEqual(['Could not apply the preset: gone again isolated']);
    await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
    const triggerAfter = combo() as HTMLElement;
    expect(triggerAfter).not.toBe(triggerBefore);
    // Deleting `presetTriggerFocusedRef.current ||` from the rollback
    // operand strands focus on <body> (settle path away-blocked,
    // activeNow was body) and fails here.
    await waitFor(() => expect(document.activeElement).toBe(triggerAfter));
  });

  it('round-39 #18c: same-preset rollback MOVED-AWAY negative — focus explicitly moved away during the flight: rollback remounts/clears but must NOT steal focus back', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let nightCalls = 0;
    let releaseFail!: () => void;
    const failGate = new Promise<void>((resolve) => { releaseFail = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p1') {
          nightCalls += 1;
          if (nightCalls === 2) { await failGate; throw new Error('gone moved away'); }
        }
      }
      return null;
    });
    const awayBtn = document.createElement('button');
    awayBtn.textContent = 'away39c';
    document.body.appendChild(awayBtn);
    try {
      render(<PresetBar wallpaperId="workshop:1" />);
      const combo = () => screen.getByRole('combobox', { name: 'Preset' });
      const choose = async (name: RegExp) => {
        fireEvent.click(combo());
        await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
      };
      await choose(/Night/);
      await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
      await choose(/Choose a preset/);
      await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
      // Re-pick Night (gated failing 2nd apply): NOT queued (pending 0
      // at choice), choose() refocuses the trigger — then focus is
      // EXPLICITLY MOVED AWAY outside the bar (clears the trigger
      // record) and blurred to <body>. No operand remains true.
      await choose(/Night/);
      await waitFor(() => expect(appliedIds).toEqual(['p1', 'p1']));
      const triggerBefore = combo() as HTMLElement;
      await act(async () => { awayBtn.focus(); });
      expect(document.activeElement).toBe(awayBtn);
      await act(async () => { awayBtn.blur(); });
      expect(document.activeElement).toBe(document.body);
      releaseFail();
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
      expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message))
        .toEqual(['Could not apply the preset: gone moved away']);
      // Same-preset rollback DID clear + remount…
      await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
      const triggerAfter = combo() as HTMLElement;
      expect(triggerAfter).not.toBe(triggerBefore);
      await act(async () => {});
      // …but must NOT steal focus: it stays on <body> where the user
      // left it. An always-refocus rollback mutant lands on the new
      // trigger and fails here.
      expect(document.activeElement).toBe(document.body);
      expect(document.activeElement).not.toBe(triggerAfter);
    } finally {
      awayBtn.remove();
    }
  });

  it('round-39 #19: SUPERSEDED apply FAILS silently — no toast, no rollback over the newer selection; the newer pick then applies', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'pA', wallpaperId: 'workshop:1', name: 'Alpha', properties: {}, adjustments: {} } as never,
        { presetId: 'pB', wallpaperId: 'workshop:1', name: 'Bravo', properties: {}, adjustments: {} } as never,
      ] },
    });
    let releaseA!: () => void;
    const gateA = new Promise<void>((resolve) => { releaseA = resolve; });
    const applied: string[] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        applied.push(presetId);
        if (presetId === 'pA') { await gateA; throw new Error('alpha gone superseded'); }
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    const choose = async (name: RegExp) => {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
    };
    await choose(/Alpha/);
    await waitFor(() => expect(applied).toEqual(['pA']));
    // Bravo supersedes Alpha while Alpha's apply is still gated.
    await choose(/Bravo/);
    await waitFor(() => expect(combo().textContent).toContain('Preset: Bravo'));
    expect(applied).toEqual(['pA']); // Bravo queued, not yet invoked
    // Alpha now FAILS — but it is superseded (seq moved): its catch must
    // return silently. A missing seq guard would toast 'alpha gone' AND
    // roll the selection back over Bravo.
    releaseA();
    await waitFor(() => expect(applied).toEqual(['pA', 'pB']));
    await act(async () => {});
    expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error')).toEqual([]);
    // The newer selection stands (no rollback to Alpha/placeholder) and
    // Bravo's apply landed as the current preset.
    expect(combo().textContent).toContain('Preset: Bravo');
    expect(combo().textContent).not.toContain('Alpha');
  });

  it('A→B→C queue: B is selected-not-applied (seq-skipped), C fails → rollback to A (last actually applied)', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'pA', wallpaperId: 'workshop:1', name: 'Alpha', properties: {}, adjustments: {} } as never,
        { presetId: 'pB', wallpaperId: 'workshop:1', name: 'Bravo', properties: {}, adjustments: {} } as never,
        { presetId: 'pC', wallpaperId: 'workshop:1', name: 'Charlie', properties: {}, adjustments: {} } as never,
      ] },
    });
    // A's apply stays gated (in flight); B and C queue behind it in the
    // component's serialized chain. C's apply will fail once it runs.
    let releaseA!: () => void;
    const gateA = new Promise<void>((resolve) => { releaseA = resolve; });
    const applied: string[] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        applied.push(presetId);
        if (presetId === 'pA') await gateA;
        if (presetId === 'pC') throw new Error('charlie gone');
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    const choose = async (name: RegExp) => {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
    };
    // Select A (apply starts, gated), then B, then C — all before A settles,
    // so B and C are queued behind A's task in the chain.
    await choose(/Alpha/);
    await waitFor(() => expect(applied).toEqual(['pA']));
    // Round-32: while A's apply is in flight the save controls are
    // disabled (controlsDisabled includes the pending apply) — the
    // settle re-enable asserts at the end are only meaningful against
    // this mid-flight baseline.
    expect((screen.getByLabelText('Preset name') as HTMLInputElement).disabled).toBe(true);
    // Round-38 slice94 #3: the SAVE button is disabled mid-apply WITH A
    // NAME FILLED — its disabled logic is `!rustTrim(name) ||
    // controlsDisabled`, so only the filled-name state distinguishes the
    // controlsDisabled operand: an invalid-name-only mutant (dropping
    // `|| controlsDisabled`) passes the empty-name mid-flight pins above
    // but would ENABLE Save here.
    fireEvent.change(screen.getByLabelText('Preset name'), { target: { value: 'MidFlight94' } });
    expect((screen.getByLabelText('Preset name') as HTMLInputElement).value).toBe('MidFlight94');
    expect((screen.getByRole('button', { name: 'Save preset' }) as HTMLButtonElement).disabled).toBe(true);
    // Round-35: the preset COMBO itself stays ENABLED mid-apply (A gated)
    // — selecting B/C to queue behind A is the whole point of the chain
    // below; a combo gated on applyPending would deadlock the queue (the
    // settle asserts at the end cannot see that: it re-enables by then).
    expect((combo() as HTMLButtonElement).disabled).toBe(false);
    await choose(/Bravo/);
    // Round-34: BETWEEN the chooses the combo shows Bravo as the current
    // selection (selected-not-applied: A's apply is still gated, so Bravo
    // has not reached the backend yet) — without this pin a combo stuck
    // on Alpha until the final rollback would pass the settled asserts.
    await waitFor(() => expect(combo().textContent).toContain('Preset: Bravo'));
    expect(applied).toEqual(['pA']);
    await choose(/Charlie/);
    // Let the chain drain: A completes (last actually applied = A), B's task
    // sees its seq superseded by C and is SKIPPED without applying, then C
    // runs and fails.
    releaseA();
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message))
      .toEqual(['Could not apply the preset: charlie gone']);
    // B was never sent to the backend (selected-not-applied), and the failed
    // C rolls the selection back to A — the last preset that actually
    // applied — not to B (the previous selection) and not to empty.
    expect(applied).toEqual(['pA', 'pC']);
    await waitFor(() => expect(combo().textContent).toContain('Preset: Alpha'));
    expect(combo().textContent).not.toContain('Bravo');
    expect(combo().textContent).not.toContain('Charlie');
    // Round-32: once the chain SETTLES (C failed + rolled back), the
    // controls re-enable — a leaked applyPending/saving claim would
    // leave the name input (and the preset combo) disabled forever.
    await waitFor(() => expect((screen.getByLabelText('Preset name') as HTMLInputElement).disabled).toBe(false));
    expect((combo() as HTMLButtonElement).disabled).toBe(false);
    // Slice94 #3 settle twin: with the name STILL filled, Save re-enables
    // on settle — proving the mid-flight disable above was the pending
    // apply gate, not the filled name.
    expect((screen.getByRole('button', { name: 'Save preset' }) as HTMLButtonElement).disabled).toBe(false);
  });
});

describe('Playlist export', () => {
  const playlist = { playlistId: 'pl1', name: 'Mix', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] };

  it('writes through the save dialog and a backend command', async () => {
    // A workshop item makes workshop:1 (but not workshop:2) referenced, so the
    // export must include only workshop:1's presets, plus every saved album slug.
    const withRef = {
      ...playlist,
      items: [{ kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: 'workshop:1' }],
    };
    const referenced = { presetId: 'keep-1', wallpaperId: 'workshop:1', name: 'Night', properties: { rain: 1 }, adjustments: {} };
    const unreferenced = { presetId: 'drop-1', wallpaperId: 'workshop:2', name: 'Other', properties: {}, adjustments: {} };
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [withRef as never],
      presetsByWallpaper: { 'workshop:1': [referenced as never], 'workshop:2': [unreferenced as never] },
      savedAlbums: [
        { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
        { albumSlug: 'bald-mountain-11-1', displayName: 'Bald Mountain', albumUrl: '', isEnabled: false, addedAt: 0 } as never,
      ],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    // Exactly one dialog and exactly one backend export for the success path.
    expect(saveMock).toHaveBeenCalledTimes(1);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'playlist_export')).toHaveLength(1);
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    expect(call).toBeTruthy();
    const args = call![1] as { path: string; contents: string };
    expect(args.path).toBe('/tmp/playlists.json');
    const exported = JSON.parse(args.contents);
    expect(exported).toMatchObject({ format: 'truongpaper-playlists', playlists: [{ playlistId: 'pl1' }] });
    // Round-39 #23: EXACT playlist contents pin — full rows (id/name/mode/
    // interval + verbatim items), not just the id: a mode/interval/items
    // mutation in the export file builder would pass the id-only match.
    expect(exported.playlists).toEqual([
      {
        playlistId: 'pl1', name: 'Mix', mode: 'mixed', intervalSeconds: 60,
        items: [{ kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: 'workshop:1' }],
      },
    ]);
    expect(exported.version).toBe(1);
    expect(exported.presets).toEqual([referenced]);
    expect(exported.albumSlugs).toEqual(['cape-horn-11-7', 'bald-mountain-11-1']);
    // Round-31 #32: the success TOAST is asserted too — the invokes above
    // passing with the toast deleted (or error-toned) would otherwise pass.
    await waitFor(() => expect(useFeedback.getState().toasts).toEqual(
      expect.arrayContaining([expect.objectContaining({ tone: 'success', message: 'Playlists saved to a file' })]),
    ));
  });

  it('round-38 slice94 #4a: export REFUSES a non-canonical album slug (typeof string is not enough) — no dialog, no backend write, named error toast', async () => {
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [playlist as never],
      presetsByWallpaper: {},
      // 'Bad Slug!' is a non-empty STRING whose canonical parse is null
      // (space + '!' fail /^[a-z0-9-]+$/) — a typeof-only export check
      // would write it and toast success over a file re-import drops.
      savedAlbums: [
        { albumSlug: 'Bad Slug!', displayName: 'Bad Album94', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
      ],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    const errorMessages = useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message);
    expect(errorMessages).toHaveLength(1);
    expect(errorMessages[0]).toContain('Could not save the playlists');
    expect(errorMessages[0]).toContain('Album entry #1');
    expect(errorMessages[0]).toContain('Bad Album94');
    expect(errorMessages[0]).toContain('is invalid');
    // Refused BEFORE the save dialog and before any backend export.
    expect(saveMock).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
    // The exporting flag never engaged (validation throws before it), so
    // the button is live for a corrected retry.
    expect((screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement).disabled).toBe(false);
  });

  it('round-39 #20: export invalid-slug NUMBERING counts entries (first invalid is #2, not #1/#3) and the label falls back to the raw slug when there is no displayName', async () => {
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [playlist as never],
      presetsByWallpaper: {},
      savedAlbums: [
        // Entry #1 is VALID — the refusal must name #2. A mutant numbering
        // from 0, or naming the LAST invalid entry, fails these pins.
        { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
        // Entry #2 (first invalid): NO displayName (empty string) → the
        // label falls back to the rust-trimmed RAW slug.
        { albumSlug: '  Bad Slug39!  ', displayName: '   ', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
        // Entry #3 (also invalid, never reached — the map throws at #2).
        { albumSlug: 'Also Bad!', displayName: 'Third Bad39', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
      ],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    const errorMessages = useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message);
    expect(errorMessages).toHaveLength(1);
    expect(errorMessages[0]).toContain('Album entry #2');
    expect(errorMessages[0]).toContain('“Bad Slug39!”'); // slug fallback label (trimmed)
    expect(errorMessages[0]).not.toContain('#3');
    expect(errorMessages[0]).not.toContain('Third Bad39');
    expect(errorMessages[0]).toContain('is invalid');
    expect(saveMock).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
  });

  it('round-39 #20: export canonical-slug ACCEPTANCE twins — padded, UPPERCASE, and full-URL slug spellings all pass validity and export verbatim', async () => {
    const paddedUpper = '  CAPE-HORN-11-7  ';
    const urlSpelling = 'https://iantruongphotography.com/album/Bald-Mountain-11-1/';
    const plain = 'seattle-street-night';
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [playlist as never],
      presetsByWallpaper: {},
      savedAlbums: [
        { albumSlug: paddedUpper, displayName: 'Padded Upper', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
        { albumSlug: urlSpelling, displayName: 'Url Spelling', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
        { albumSlug: plain, displayName: 'Plain', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
      ],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    expect(saveMock).toHaveBeenCalledTimes(1);
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    expect(call).toBeTruthy();
    const exported = JSON.parse((call![1] as { contents: string }).contents);
    // Canonical PARSE accepts all three spellings (padded/uppercase/URL);
    // the exported slug list carries the RAW stored spellings verbatim.
    expect(exported.albumSlugs).toEqual([paddedUpper, urlSpelling, plain]);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
    expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(false);
  });

  it('round-38 slice94 #4b: export preset matching TRIMS the workshop id — padded playlist item wallpaperId matches the exact presets key', async () => {
    const referenced = { presetId: 'keep-trim1', wallpaperId: 'workshop:1', name: 'Night', properties: { rain: 1 }, adjustments: {} };
    const unreferenced = { presetId: 'drop-trim1', wallpaperId: 'workshop:2', name: 'Other', properties: {}, adjustments: {} };
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      // Item id PADDED: the referenced set is built with rustTrim, so this
      // still references workshop:1's presets (an exact-match mutant on
      // the item side would export zero presets here).
      playlists: [{ ...playlist, items: [{ kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: '  workshop:1  ' }] } as never],
      presetsByWallpaper: { 'workshop:1': [referenced as never], 'workshop:2': [unreferenced as never] },
      savedAlbums: [
        { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
      ],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    expect(saveMock).toHaveBeenCalledTimes(1);
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    expect(call).toBeTruthy();
    const exported = JSON.parse((call![1] as { contents: string }).contents);
    expect(exported.presets).toEqual([referenced]);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
  });

  it('round-38 slice94 #4c: export preset matching TRIMS the workshop id — padded presetsByWallpaper KEY matches the exact item id', async () => {
    const referenced = { presetId: 'keep-trim2', wallpaperId: 'workshop:1', name: 'Night', properties: { rain: 1 }, adjustments: {} };
    const unreferenced = { presetId: 'drop-trim2', wallpaperId: 'workshop:2', name: 'Other', properties: {}, adjustments: {} };
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [{ ...playlist, items: [{ kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: 'workshop:1' }] } as never],
      // Key PADDED: the export loop trims each presetsByWallpaper key
      // before the referenced-set lookup (a key-side exact-match mutant
      // would export zero presets here).
      presetsByWallpaper: { '  workshop:1  ': [referenced as never], 'workshop:2': [unreferenced as never] },
      savedAlbums: [
        { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
      ],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    expect(saveMock).toHaveBeenCalledTimes(1);
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    expect(call).toBeTruthy();
    const exported = JSON.parse((call![1] as { contents: string }).contents);
    expect(exported.presets).toEqual([referenced]);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
  });

  it('does nothing when the dialog is cancelled', async () => {
    saveMock.mockResolvedValueOnce(null);
    useAppStore.setState({ playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true, playlists: [playlist as never] });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    // The save dialog was invoked (there is a non-empty playlist to export)…
    expect(saveMock).toHaveBeenCalledTimes(1);
    // …but cancelling it writes nothing through the backend.
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
    // Round-32: a cancel is SILENT — ZERO toasts of any tone (once the
    // handler settles and the button re-enables, no success/error/info
    // toast may have been pushed for the cancelled dialog).
    await waitFor(() => expect((screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement).disabled).toBe(false));
    expect(useFeedback.getState().toasts).toEqual([]);
    // Round-31 #31: the exporting flag is RELEASED after a cancel — an
    // immediate re-click runs a fresh export to success (a leaked flag
    // would leave the button disabled / the handler early-returning).
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    expect(saveMock).toHaveBeenCalledTimes(2);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'playlist_export')).toHaveLength(1);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
  });

  it('round-32: export mid-flight — button disabled + aria-busy while the save dialog is open, second click is a no-op', async () => {
    useAppStore.setState({ playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true, playlists: [playlist as never] });
    // Gate the save dialog: the export stays mid-flight (dialog open)
    // until released — the state the button/disabled pins must observe.
    let releaseSave!: (path: string) => void;
    saveMock.mockImplementationOnce(() => new Promise<string>((resolve) => { releaseSave = resolve; }));
    render(<PlaylistsView />);
    const exportBtn = () => screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement;
    await act(async () => { fireEvent.click(exportBtn()); });
    await waitFor(() => expect(saveMock).toHaveBeenCalledTimes(1));
    // Mid-flight (dialog gated): disabled AND aria-busy — a dropped
    // disabled/aria-busy binding passes every settled-state assert.
    await waitFor(() => expect(exportBtn().disabled).toBe(true));
    expect(exportBtn().getAttribute('aria-busy')).toBe('true');
    // Second click while mid-flight: no-op — no second dialog, no export.
    await act(async () => { fireEvent.click(exportBtn()); });
    expect(saveMock).toHaveBeenCalledTimes(1);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
    // Release the dialog: the single export lands, success toast fires,
    // and the button re-enables with aria-busy cleared.
    await act(async () => { releaseSave('/tmp/playlists.json'); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'playlist_export')).toHaveLength(1);
    await waitFor(() => expect(exportBtn().disabled).toBe(false));
    expect(exportBtn().getAttribute('aria-busy')).toBe('false');
  });
});
