// src/components/views/SettingsView.tsx
// Settings: performance, power policy, startup, Steam account & signed auto-updates.
import React, { useEffect, useMemo, useRef, useState } from 'react';
import { Download, LogIn, LogOut, RefreshCw, Upload } from 'lucide-react';
import { open as openDialog, save as saveDialog } from '@tauri-apps/plugin-dialog';
import { isCancelMessage, useAppStore } from '../../store/useAppStore';
import { confirmAction, toast } from '../../store/feedback';
import { plural } from '../../lib/format';
import {
  appVersion,
  availableUpdate,
  checkForUpdate,
  installUpdate,
  onUpdateChange,
  type AvailableUpdate,
} from '../../services/updates';
import { invoke } from '@tauri-apps/api/core';
import type { AppSettings, BackupImportSummary, GpuAdapterInfo } from '../../types/ipc';
import { Dropdown } from '../Dropdown';
import { SectionTitle, SegmentedControl, ToggleRow, ViewHeader } from '../ui';
import { isAnyPlaylistsBusy, setPlaylistsBusy, usePlaylistsBusy } from '../playlistsBusy';
import { clearDownloadCancelling } from '../WallpaperCard';
import { bumpSavingCount, getSettingsBusyState, isBackupImporting, setSettingsBusy, updateBackupSummary, useSettingsBusy } from '../settingsBusy';

const FPS_OPTIONS = [
  ['30', 'Battery saver (30)'],
  ['60', 'Smooth (60)'],
  ['120', 'Very smooth (120)'],
  ['display_native', 'Match display'],
] as const;

// No "Picture quality" control: the preset was never wired to the renderers, so Settings
// does not offer it (the backend field remains for compatibility).
const BATTERY_OPTIONS = [
  ['continue_playing', 'Keep playing'],
  ['pause_animations', 'Freeze the picture'],
] as const satisfies ReadonlyArray<readonly [AppSettings['batteryPolicy'], string]>;

/**
 * The picker value for a stored policy, including legacy spellings: 'continue' is the old
 * keep-playing value, and the removed 'switch_to_photo' paused the live wallpaper on
 * battery (it swaps to a still) — its effective remaining choice is 'pause_animations'.
 */
const effectiveBatteryPolicy = (value: string): AppSettings['batteryPolicy'] =>
  value === 'continue' || value === 'continue_playing' ? 'continue_playing' : 'pause_animations';

const parseFps = (v: string): AppSettings['fpsCap'] =>
  v === 'display_native' ? 'display_native' : (Number(v) as 30 | 60 | 120);

/** Windows defaults add Shift: AltGr is Ctrl+Alt there. */
const HOTKEY_SHIFT = /Win/.test(navigator.platform) ? 'Shift+' : '';

/** Rust `str::trim` (Unicode Pattern_White_Space) — NOT JS trim: Rust trims
 *  NEL (U+0085) but not FEFF (U+FEFF), and JS does the opposite. The backend
 *  sanitizes hotkeys/adapter names with Rust trim, so change detection and
 *  saved values must use the same set or a padded value reads as changed
 *  (or unchanged) when the backend sees the opposite. */
export const rustTrim = (s: unknown): string =>
  typeof s === 'string'
    ? s.replace(/^[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+/, '')
      .replace(/[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+$/, '')
    : '';

/** Guarded error text: a throwing `message` getter or `toString` on the
 *  caught value must never escape the update-check catches. */
const safeErrorText = (error: unknown): string => {
  try {
    if (error instanceof Error) {
      try {
        const message: unknown = error.message;
        if (typeof message === 'string' && message) return message;
      } catch { /* fall through to String(error) */ }
    }
  } catch { return 'Unknown error'; }
  try {
    const text = String(error);
    return text || 'Unknown error';
  } catch { return 'Unknown error'; }
};

/** Update-check sequencing token, MODULE-shared: a check started before a
 *  remount (tab switch unmounts Settings) must stay stale after remount —
 *  a per-instance ref resetting to 0 let the old check's resolution land
 *  as current on the new instance and overwrite its state. */
let sharedUpdateCheckSeq = 0;
/** Away tracking during a busy window (ToggleRow pattern, ui.tsx): while
 *  `busyRef` is set, a pointer/focus/keyboard-scroll move outside `isInside`
 *  — or any wheel/touch/scroll/move, even over the busy control itself —
 *  cancels the pending settle refocus via `onAway`. Focus lost to our own
 *  disable sits on <body>, so a click on a non-focusable element elsewhere
 *  fires no focusin to clear the record on its own. */
function useBusyAwayCancels(
  busyRef: { current: boolean },
  isInside: (target: EventTarget | null) => boolean,
  onAway: (event: Event) => void,
): void {
  useEffect(() => {
    const outside = (event: Event) => !(event.target instanceof Node && isInside(event.target));
    const onPointer = (event: Event) => { if (busyRef.current && outside(event)) onAway(event); };
    // Wheel/touch/scroll pass their event through: callers that park focus
    // programmatically distinguish the park's own induced scroll (and a
    // modal's internal scroll) from a genuine user wheel/scroll away.
    const onWheelAway = (event: Event) => { if (busyRef.current) onAway(event); };
    const onKeyDown = (event: Event) => {
      if (!busyRef.current) return;
      const key = (event as KeyboardEvent).key;
      if (key !== 'ArrowLeft' && key !== 'ArrowRight' && key !== 'ArrowUp' && key !== 'ArrowDown'
        && key !== 'PageDown' && key !== 'PageUp' && key !== 'Home' && key !== 'End' && key !== ' ' && key !== 'Spacebar') return;
      if (outside(event)) onAway(event);
    };
    const onFocusIn = (event: Event) => { if (busyRef.current && outside(event)) onAway(event); };
    document.addEventListener('pointerdown', onPointer, true);
    document.addEventListener('wheel', onWheelAway, true);
    document.addEventListener('touchmove', onWheelAway, true);
    document.addEventListener('scroll', onWheelAway, true);
    document.addEventListener('keydown', onKeyDown, true);
    document.addEventListener('focusin', onFocusIn, true);
    return () => {
      document.removeEventListener('pointerdown', onPointer, true);
      document.removeEventListener('wheel', onWheelAway, true);
      document.removeEventListener('touchmove', onWheelAway, true);
      document.removeEventListener('scroll', onWheelAway, true);
      document.removeEventListener('keydown', onKeyDown, true);
      document.removeEventListener('focusin', onFocusIn, true);
    };
  }, []);
}

/** Rust `eq_ignore_ascii_case`: fold A–Z only, never Unicode-lowercase. */
const asciiFold = (s: string): string => s.replace(/[A-Z]/g, (c) => c.toLowerCase());

/** Two accelerator fields saved together. */
const GlobalShortcuts: React.FC<{ nextHotkey: string; pauseHotkey: string; disabled?: boolean; onSavingChange?: (delta: number) => void; onSave?: (partial: Partial<AppSettings>) => Promise<void> }> = ({ nextHotkey, pauseHotkey, disabled = false, onSavingChange, onSave }) => {
  const updateSettings = useAppStore((s) => s.updateSettings);
  // Draft, saving flag and status live in the module registry: leaving the
  // Settings tab mid-edit or mid-save must not lose the typed values or the
  // in-flight/failure state (a null draft simply follows the saved props).
  const registry = useSettingsBusy();
  // Typeof-guarded input values: a non-string saved prop or a hostile
  // registry draft (non-string/throwing field) reads as the saved
  // string (or ''), never a non-string input value. Each draft field
  // degrades independently.
  const safeNextHotkey = typeof nextHotkey === 'string' ? nextHotkey : '';
  const safePauseHotkey = typeof pauseHotkey === 'string' ? pauseHotkey : '';
  const draftField = (field: 'next' | 'pause'): string | null => {
    try {
      const draft: unknown = registry.hotkeyDraft;
      if (!draft || typeof draft !== 'object') return null;
      const value: unknown = (draft as Record<string, unknown>)[field];
      return typeof value === 'string' ? value : null;
    } catch { return null; }
  };
  const next = draftField('next') ?? safeNextHotkey;
  const pause = draftField('pause') ?? safePauseHotkey;
  const status = registry.hotkeyStatus;
  const saving = registry.hotkeySaving;
  const dirty = rustTrim(next) !== rustTrim(nextHotkey) || rustTrim(pause) !== rustTrim(pauseHotkey);
  const draftNextRef = useRef(next);
  draftNextRef.current = next;
  const draftPauseRef = useRef(pause);
  draftPauseRef.current = pause;
  // Settle focus recovery: saving disables the button AND both inputs,
  // dropping a focused control's focus to <body> with no reclaim. Record
  // which control held focus (blur during the disabling render must not
  // clear it) and hand focus back on settle — to the same control, or to
  // an input when the save button stays disabled (a successful save is
  // no longer dirty).
  const nextInputRef = useRef<HTMLInputElement>(null);
  const pauseInputRef = useRef<HTMLInputElement>(null);
  const saveShortcutsBtnRef = useRef<HTMLButtonElement>(null);
  const shortcutFocusKindRef = useRef<'next' | 'pause' | 'save' | null>(null);
  const shortcutSavingRenderRef = useRef(saving);
  shortcutSavingRenderRef.current = saving;
  // Deferred refocus: at save settle every candidate can be disabled by the
  // PARENT (an install/backup started while the save flew). Parking focus
  // on the heading there must not consume the record — when the parent
  // re-enables, the deferred kind refocuses its control from the parked
  // heading/body instead of stranding focus on the heading.
  const shortcutDeferredRef = useRef<{ kind: 'next' | 'pause' | 'save'; heading: HTMLElement | null } | null>(null);
  const shortcutBusyRenderRef = useRef(saving || disabled);
  shortcutBusyRenderRef.current = saving || disabled;
  const prevShortcutSavingRef = useRef(saving);
  const prevShortcutDisabledRef = useRef(disabled);
  useBusyAwayCancels(
    shortcutBusyRenderRef,
    (target) => target instanceof Node && [nextInputRef.current, pauseInputRef.current, saveShortcutsBtnRef.current]
      .some((el) => !!el && el.contains(target)),
    (event) => {
      // The heading park is OUR programmatic focus landing while the
      // parent keeps everything disabled: the park's OWN focusin (target
      // is the heading) and the scroll IT induces (a scroll event while
      // the heading holds focus) must not self-cancel the deferred
      // record, or the re-enable below finds no deferred kind and strands
      // focus on the heading. Genuine user away moves DO cancel even
      // while the heading holds focus at event time: a pointerdown
      // outside fires BEFORE any focus change (activeElement is still
      // the heading), and a wheel/touch/keyboard-scroll is the user
      // deliberately scrolling away — those clear the record here.
      const deferred = shortcutDeferredRef.current;
      if (deferred && deferred.heading) {
        if (event.type === 'focusin' && event.target === deferred.heading) return;
        if (event.type === 'scroll' && document.activeElement === deferred.heading) return;
      }
      shortcutFocusKindRef.current = null; shortcutDeferredRef.current = null;
    },
  );
  useEffect(() => {
    const wasSaving = prevShortcutSavingRef.current;
    prevShortcutSavingRef.current = saving;
    const wasDisabled = prevShortcutDisabledRef.current;
    prevShortcutDisabledRef.current = disabled;
    const btn = saveShortcutsBtnRef.current;
    const nextInput = nextInputRef.current;
    const pauseInput = pauseInputRef.current;
    const usable = (el: HTMLElement | null) => !!el && !(el as HTMLInputElement).disabled;
    const tryCandidates = (kind: 'next' | 'pause' | 'save'): boolean => {
      const primary = kind === 'save' ? btn : kind === 'next' ? nextInput : pauseInput;
      const hit = [primary, nextInput, pauseInput, btn].find((el) => usable(el));
      if (!hit) return false;
      hit.focus();
      return true;
    };
    if (wasSaving && !saving) {
      const kind = shortcutFocusKindRef.current;
      shortcutFocusKindRef.current = null;
      if (!kind || document.activeElement !== document.body) { shortcutDeferredRef.current = null; return; }
      if (tryCandidates(kind)) { shortcutDeferredRef.current = null; return; }
      // All candidates disabled (parent busy): fall back to the heading
      // and keep the deferred record for the re-enable below.
      const heading = document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]');
      shortcutDeferredRef.current = { kind, heading };
      heading?.focus();
      return;
    }
    if (wasDisabled && !disabled && shortcutDeferredRef.current) {
      const deferred = shortcutDeferredRef.current;
      const active = document.activeElement;
      if (active !== document.body && deferred.heading && active !== deferred.heading) {
        shortcutDeferredRef.current = null;
        return;
      }
      if (tryCandidates(deferred.kind)) shortcutDeferredRef.current = null;
    }
  }, [saving, disabled]);
  const shortcutBlur = (kind: 'next' | 'pause' | 'save') => (event: React.FocusEvent) => {
    if (shortcutSavingRenderRef.current) return;
    if (shortcutFocusKindRef.current === kind
      && !(event.relatedTarget instanceof Node && (event.currentTarget as HTMLElement).contains(event.relatedTarget))) {
      shortcutFocusKindRef.current = null;
    }
  };
  useEffect(() => {
    // Prev props live in the module registry, not a per-instance ref: a
    // remount re-initializing the ref from current props would call an
    // external replacement that landed while unmounted "no change" and
    // keep the stale draft over the new saved values.
    const prev = getSettingsBusyState().hotkeyPrevProps ?? { nextHotkey, pauseHotkey };
    const external = prev.nextHotkey !== nextHotkey || prev.pauseHotkey !== pauseHotkey;
    if (!external) {
      if (!getSettingsBusyState().hotkeyPrevProps) setSettingsBusy({ hotkeyPrevProps: { nextHotkey, pauseHotkey } });
      return; // a null draft follows the props; a typed draft is preserved
    }
    const reconciled = { nextHotkey, pauseHotkey };
    // Our own writes echoed back through the props, and a failed save's
    // revert to the pre-edit values, are not external replacements (the
    // protection record lives in the registry with the draft, so this
    // survives a remount mid-save too).
    const protection = getSettingsBusyState().hotkeyProtection;
    if (protection && protection.nextHotkey === nextHotkey && protection.pauseHotkey === pauseHotkey) {
      if (protection.kind === 'self'
        && rustTrim(draftNextRef.current) === rustTrim(nextHotkey) && rustTrim(draftPauseRef.current) === rustTrim(pauseHotkey)) {
        // Echo of our own save, draft still what we saved: settle to props —
        // unless the save is still in flight, in which case keep the draft
        // until success is confirmed (a later failure must still have the
        // attempted values; the save's own success path nulls the draft).
        if (getSettingsBusyState().hotkeySaving) {
          setSettingsBusy({ hotkeyProtection: null, hotkeyPrevProps: reconciled });
        } else {
          setSettingsBusy({ hotkeyProtection: null, hotkeyDraft: null, hotkeyPrevProps: reconciled });
        }
      } else {
        // Failed-save revert (keep the attempted draft for fix-and-retry), or
        // our echo while the user has since typed on: consume the one-shot
        // protection and keep the current draft.
        setSettingsBusy({ hotkeyProtection: null, hotkeyPrevProps: reconciled });
      }
      return;
    }
    // A genuine external replacement (e.g. a backup restore) wins over a
    // draft. Consuming any stale protection here too stops it lingering and
    // later swallowing an unrelated change carrying the same values.
    setSettingsBusy({ hotkeyProtection: null, hotkeyDraft: null, hotkeyPrevProps: reconciled, hotkeyStatus: null });
  }, [nextHotkey, pauseHotkey]);
  const save = async (event: React.FormEvent) => {
    event.preventDefault();
    // Live recheck at entry (sync claim below): the rendered `saving` can
    // lag a same-tick claim from a remounted/other instance of this form.
    // Full busy set (every field, not just hotkeySaving): an ordinary save,
    // install, backup action or download-missing batch in flight gates
    // this save exactly as it gates the rendered controls.
    const liveBusySave = getSettingsBusyState();
    if (saving || disabled || liveBusySave.hotkeySaving || liveBusySave.savingCount > 0 || liveBusySave.installing || liveBusySave.backupAction !== null || liveBusySave.downloadingMissing) return;
    setSettingsBusy({ hotkeyStatus: null, hotkeySaving: true });
    // Route through the parent's ordinary-save counter too: while a hotkey save
    // is in flight every other settings control (backup included) stays gated,
    // instead of this save bypassing savingCount entirely.
    onSavingChange?.(1);
    const attempted = { nextHotkey: rustTrim(next), pauseHotkey: rustTrim(pause) };
    const preEdit = { nextHotkey, pauseHotkey };
    setSettingsBusy({ hotkeyProtection: { kind: 'self', ...attempted } });
    try {
      // Through the parent's restore gate when provided: a backup restore
      // replacing settings wholesale must not be raced by this save (the
      // gate rejects, and the catch below surfaces it as the status).
      await (onSave ?? updateSettings)(attempted);
      if (rustTrim(draftNextRef.current) === attempted.nextHotkey && rustTrim(draftPauseRef.current) === attempted.pauseHotkey) {
        setSettingsBusy({ hotkeyDraft: null });
      }
      setSettingsBusy({ hotkeyStatus: { error: false, text: 'Shortcuts saved' } });
      toast.success('Shortcuts saved');
    } catch (err) {
      // Restore the attempted draft: a self-echo may already have settled
      // (nulled) it before the failure landed, and the fields must keep
      // showing what the user typed so it can be fixed and retried.
      setSettingsBusy({
        hotkeyDraft: { next: attempted.nextHotkey, pause: attempted.pauseHotkey },
        hotkeyProtection: { kind: 'failed', ...preEdit },
        hotkeyStatus: { error: true, text: safeErrorText(err) },
      });
    } finally {
      onSavingChange?.(-1);
      setSettingsBusy({ hotkeySaving: false });
    }
  };
  return (
    <>
      <SectionTitle>Keyboard shortcuts</SectionTitle>
      <form className="card" style={{ padding: 16 }} onSubmit={(e) => void save(e)}>
        <label className="settings-field">
          <span>Next wallpaper</span>
          <input ref={nextInputRef} type="text" className="button" placeholder={`CmdOrCtrl+Alt+${HOTKEY_SHIFT}Right`} value={next} disabled={saving || disabled}
            onFocus={() => { shortcutFocusKindRef.current = 'next'; }} onBlur={shortcutBlur('next')}
            onChange={(e) => setSettingsBusy({ hotkeyDraft: { next: e.target.value, pause }, hotkeyStatus: null })} />
        </label>
        <label className="settings-field">
          <span>Pause / resume</span>
          <input ref={pauseInputRef} type="text" className="button" placeholder={`CmdOrCtrl+Alt+${HOTKEY_SHIFT}P`} value={pause} disabled={saving || disabled}
            onFocus={() => { shortcutFocusKindRef.current = 'pause'; }} onBlur={shortcutBlur('pause')}
            onChange={(e) => setSettingsBusy({ hotkeyDraft: { next, pause: e.target.value }, hotkeyStatus: null })} />
        </label>
        <div className="view-subtitle" style={{ marginBottom: 10 }}>
          For example CmdOrCtrl+Alt+{HOTKEY_SHIFT}Right. Leave empty to turn off.
        </div>
        <div style={{ display: 'flex', gap: 10, alignItems: 'center' }}>
          <button type="submit" ref={saveShortcutsBtnRef} className="button" disabled={!dirty || saving || disabled}
            onFocus={() => { shortcutFocusKindRef.current = 'save'; }} onBlur={shortcutBlur('save')}
            onClick={() => { shortcutFocusKindRef.current = 'save'; }}>{saving ? 'Saving…' : 'Save shortcuts'}</button>
          {status && <span role={status.error ? 'alert' : 'status'} style={{ fontSize: 12, color: status.error ? '#e3b1b1' : 'var(--text-secondary)' }}>{status.text}</span>}
        </div>
      </form>
    </>
  );
};

const GPU_KIND_LABEL: Record<GpuAdapterInfo['kind'], string> = { integrated: 'integrated', dedicated: 'dedicated', other: 'other' };

/**
 * Which GPU draws photos and scenes: one entry per GPU. The GPU the displays are connected to
 * is recommended and stored as `auto`, so it follows the monitors; any other GPU is picked by
 * name. Older `integrated` / `dedicated` values show as the GPU they land on.
 */
export const GpuPicker: React.FC<{ value: string; onChange: (next: string) => void; disabled?: boolean }> = ({ value, onChange, disabled = false }) => {
  const [adapters, setAdapters] = useState<GpuAdapterInfo[] | null>(null);
  const [loadFailed, setLoadFailed] = useState(false);
  // Per-call token: the initial load and the post-change reload (and any
  // backoff retry) race each other, and only the newest call may publish.
  const loadTokenRef = useRef(0);
  // Whether a good list has landed for the CURRENT value: loadFailed may
  // only be claimed when no good list is retained (a later reload failure
  // must not brand a retained good list "couldn't load").
  const hasListRef = useRef(false);
  useEffect(() => {
    // A value change restarts the load from the loading placeholder, so a
    // saved adapter is never judged against the previous value's list
    // ("(not found)" only once a list for THIS value has actually landed).
    setAdapters(null);
    setLoadFailed(false);
    hasListRef.current = false;
    let cancelled = false;
    let retryTimer: number | undefined;
    // Generation of the pending retry: a timer scheduled by a superseded
    // attempt must not fire a load at all (its token check alone would
    // still mint a fresh load that races the current one).
    let retryGeneration = 0;
    const scheduleRetry = (attempt: number) => {
      const generation = ++retryGeneration;
      if (retryTimer !== undefined) window.clearTimeout(retryTimer);
      retryTimer = window.setTimeout(() => {
        if (cancelled || generation !== retryGeneration) return;
        retryTimer = undefined;
        load(attempt + 1);
      }, Math.min(8000, 500 * 2 ** attempt));
    };
    const load = (attempt: number) => {
      const token = ++loadTokenRef.current;
      // Promise-normalized invocation: a synchronous throw from invoke()
      // must route into the catch below (retry path) instead of escaping
      // load() before any handler attaches and stranding the picker.
      Promise.resolve().then(() => invoke<GpuAdapterInfo[]>('gpu_list_adapters'))
        .then((list) => {
          if (cancelled || token !== loadTokenRef.current) return;
          // An empty-but-successful list has not landed: the adapter
          // enumeration may not be ready yet, and judging a saved adapter
          // against [] would claim "(not found)" for a GPU that exists.
          // Keep retrying with bounded backoff until non-empty or the
          // value changes (effect cleanup cancels).
          if (!Array.isArray(list) || list.length === 0) { scheduleRetry(attempt); return; }
          // Success ends the retry chain: clear any pending retry timer and
          // bump its generation, or the stale timer fires a redundant load
          // (and re-arms a ≤8s poll) after the good list has landed.
          retryGeneration += 1;
          if (retryTimer !== undefined) { window.clearTimeout(retryTimer); retryTimer = undefined; }
          hasListRef.current = true;
          setAdapters(list);
          setLoadFailed(false);
        })
        .catch(() => {
          if (cancelled || token !== loadTokenRef.current) return;
          // Keep the previous good list (never blank it on failure) and
          // retry with backoff until a load succeeds or the value changes.
          // loadFailed only when NO good list is retained for this value.
          if (!hasListRef.current) setLoadFailed(true);
          scheduleRetry(attempt);
        });
    };
    load(0);
    // The renderer restarts on the new GPU a moment after a change; show which one it took.
    const timer = window.setTimeout(() => load(0), 2500);
    return () => {
      cancelled = true;
      retryGeneration += 1;
      loadTokenRef.current += 1;
      window.clearTimeout(timer);
      if (retryTimer !== undefined) window.clearTimeout(retryTimer);
    };
  }, [value]);
  const list = adapters ?? [];
  // The backend list is untrusted-shaped at runtime: non-object entries
  // (null/primitives — `.recommended`/`.name` on null throws, `rustTrim`
  // on a non-string throws) and entries whose name is not a string are
  // skipped for every derivation below (recommended/offerable/in-use).
  // Snapshot each usable adapter ONCE (name/kind/recommended/inUse read a
  // single time into plain fields): every derivation below (recommended,
  // offerable, named/ofKind matching, in-use label) reads the snapshots, so
  // a throwing/changing getter on the foreign entry can neither throw a
  // later derivation nor make two derivations disagree about one adapter.
  const usableList: GpuAdapterInfo[] = ((): GpuAdapterInfo[] => {
    const out: GpuAdapterInfo[] = [];
    try {
      const rawList: unknown[] = (() => { try { return Array.isArray(list) ? list : []; } catch { return []; } })();
      for (const a of rawList) {
        try {
          if (!a || typeof a !== 'object') continue;
          let name: unknown;
          try { name = (a as { name?: unknown }).name; } catch { continue; }
          if (typeof name !== 'string') continue;
          let kind: unknown;
          try { kind = (a as { kind?: unknown }).kind; } catch { kind = undefined; }
          let recommended = false;
          try { recommended = !!(a as { recommended?: unknown }).recommended; } catch { recommended = false; }
          let inUse = false;
          try { inUse = !!(a as { inUse?: unknown }).inUse; } catch { inUse = false; }
          out.push({ name, kind, recommended, inUse } as GpuAdapterInfo);
        } catch { /* skip this entry */ }
      }
    } catch { /* whole-iteration guard: keep the collected prefix */ }
    return out;
  })();
  const findUsable = (pred: (a: GpuAdapterInfo) => boolean): GpuAdapterInfo | undefined => {
    try { return usableList.find((a) => { try { return pred(a); } catch { return false; } }); }
    catch { return undefined; }
  };
  const recommended = findUsable((a) => !!a.recommended) ?? findUsable((a) => a.kind === 'integrated') ?? usableList[0];
  const keyOf = (a: GpuAdapterInfo): string => (a === recommended ? 'auto' : `adapter:${a.name}`);
  // Don't offer adapters the backend would reject as a setting: a name over
  // 200 characters (`is_valid_setting`) or whitespace-only (Rust trim).
  const offerable = usableList.filter((a) => {
    try { return rustTrim(a.name) !== '' && [...a.name].length <= 200; } catch { return false; }
  });
  const gpuKindLabel = (a: GpuAdapterInfo): string => {
    try {
      const k: unknown = a.kind;
      return typeof k === 'string' && Object.hasOwn(GPU_KIND_LABEL, k)
        ? GPU_KIND_LABEL[k as keyof typeof GPU_KIND_LABEL]
        : 'other';
    } catch { return 'other'; }
  };
  const options: Array<readonly [string, string]> = offerable.length === 0
    ? [['auto', 'Automatic (recommended)']]
    : offerable.flatMap((a) => {
        try {
          return [[keyOf(a), `${a.name} (${gpuKindLabel(a)}${a === recommended && offerable.length > 1 ? ', recommended' : ''})`] as const];
        } catch { return []; }
      });
  // 'auto' is always offered: when the recommended adapter itself is not
  // offerable (invalid name), no mapped option carries the 'auto' key.
  if (!options.some(([key]) => key === 'auto')) options.unshift(['auto', 'Automatic (recommended)']);
  // Show a saved name or kind as the GPU it lands on. Matching mirrors the
  // backend: Rust-trim both sides, ASCII-fold only (no Unicode lowercase),
  // and over the OFFERABLE list only — a GPU the backend would reject as a
  // setting must not be matched (and offered) as the saved value.
  // typeof guard: a non-string saved value (malformed settings) can be
  // neither a kind, 'auto', nor an adapter name — it lands on 'auto'
  // instead of throwing the trim / the not-found `selected.replace`.
  const safeValue = typeof value === 'string' ? value : 'auto';
  const trimmedValue = rustTrim(safeValue);
  const named = trimmedValue.startsWith('adapter:')
    ? offerable.find((a) => asciiFold(rustTrim(a.name)) === asciiFold(rustTrim(trimmedValue.slice('adapter:'.length))))
    : undefined;
  // Mirror the backend's kind_order (gpu_select.rs): the other named kind
  // next, then 'other' — with only other-kind adapters the legacy value
  // lands on the FIRST other adapter, not on 'auto'/the recommended one.
  const safeKindOf = (a: GpuAdapterInfo): unknown => {
    try { return a.kind; } catch { return undefined; }
  };
  const ofKind = safeValue === 'integrated' || safeValue === 'dedicated'
    ? offerable.find((a) => safeKindOf(a) === safeValue) ?? offerable.find((a) => safeKindOf(a) !== 'other') ?? offerable[0]
    : undefined;
  const landed = named ?? ofKind;
  const selected = landed ? keyOf(landed)
    : safeValue === 'auto' ? 'auto'
    // Legacy integrated/dedicated are retained while the list is still
    // loading (or failed to load): collapsing them to 'auto' would claim a
    // choice the user never saved; the not-found push below labels them
    // with the loading/failure note instead.
    : safeValue === 'integrated' || safeValue === 'dedicated'
      ? (adapters === null || loadFailed ? safeValue : 'auto')
      : safeValue;
  // A saved adapter missing from the list is only "(not found)" once a load has
  // actually succeeded: while loading show a placeholder, and on failure retain
  // the saved name with an error note instead of claiming it does not exist.
  if (!options.some(([key]) => key === selected)) {
    const suffix = loadFailed ? " (couldn't load list)" : adapters === null ? ' (loading…)' : ' (not found)';
    options.push([selected, selected.replace(/^adapter:/, '') + suffix]);
  }
  const inUse = findUsable((a) => !!a.inUse);
  // Settle refocus (trigger/heading pattern): a save disables the picker
  // trigger, dropping its focus to <body>. Record trigger focus (blur
  // while disabling must not clear it) and hand focus back on re-enable —
  // to the trigger, or the view heading when the trigger stays unusable
  // (no adapters). An away move during the disabled window cancels.
  const gpuWrapRef = useRef<HTMLDivElement>(null);
  const gpuHadFocusRef = useRef(false);
  const gpuBusyRenderRef = useRef(disabled);
  gpuBusyRenderRef.current = disabled;
  useBusyAwayCancels(
    gpuBusyRenderRef,
    (target) => target instanceof Node && !!gpuWrapRef.current?.contains(target),
    () => { gpuHadFocusRef.current = false; },
  );
  const prevGpuDisabledRef = useRef(disabled);
  useEffect(() => {
    const wasDisabled = prevGpuDisabledRef.current;
    prevGpuDisabledRef.current = disabled;
    if (!wasDisabled || disabled || !gpuHadFocusRef.current) return;
    gpuHadFocusRef.current = false;
    if (document.activeElement !== document.body) return;
    const trigger = gpuWrapRef.current?.querySelector<HTMLElement>('button[role="combobox"]:not(:disabled)');
    if (trigger) trigger.focus();
    else document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]')?.focus();
  }, [disabled]);
  return (
    <div ref={gpuWrapRef}
      onFocusCapture={() => { gpuHadFocusRef.current = true; }}
      onBlurCapture={(event) => {
        if (gpuBusyRenderRef.current) return;
        const next = event.relatedTarget as Node | null;
        if (!(next instanceof Node && gpuWrapRef.current?.contains(next))) gpuHadFocusRef.current = false;
      }}>
      <div style={{ fontSize: 13, margin: '14px 0 2px' }}>Graphics card</div>
      <div className="view-subtitle" style={{ marginTop: 0, marginBottom: 8 }}>
        The recommended GPU drives your displays.
        {usableList.length === 1 && ' This computer has one GPU.'}
      </div>
      <Dropdown<string> label="Graphics card" value={selected} options={options} disabled={disabled} onChange={(next) => { if (next !== selected) onChange(next); }} />
      {inUse && <div className="view-subtitle" role="status" style={{ marginTop: 6 }}>In use: {inUse.name}</div>}
    </div>
  );
};

const BACKUP_FILTER = [{ name: 'TruongPaper backup', extensions: ['json'] }];

/** Save everything to one file, or restore it on this or another computer. */
const BackupSection: React.FC<{ disabled?: boolean }> = ({ disabled = false }) => {
  const exportBackup = useAppStore((s) => s.exportBackup);
  const importBackup = useAppStore((s) => s.importBackup);
  const downloadWorkshopItem = useAppStore((s) => s.downloadWorkshopItem);
  // Busy flags and the restore summary live in the module registry (subscribed
  // via useSyncExternalStore): leaving the tab mid-export/import/download (or
  // after a restore) and coming back reflects the current state instead of
  // dead local state resetting to defaults. Busy includes downloading missing
  // wallpapers, not just export/import, so no other settings writes race it.
  const busyState = useSettingsBusy();
  const busyAction = busyState.backupAction;
  const downloadingMissing = busyState.downloadingMissing;
  const setBusyAction = (value: 'export' | 'import' | null) => setSettingsBusy({ backupAction: value });
  const setDownloadingMissing = (value: boolean) => setSettingsBusy({ downloadingMissing: value });
  const busy = busyAction !== null || downloadingMissing;
  const playlistsBusyState = usePlaylistsBusy();
  const playlistsBusyAny = playlistsBusyState.savingDraft || playlistsBusyState.importingPlaylists || playlistsBusyState.deletingPlaylist;
  const summary = busyState.backupSummary;
  // Count fields render through `plural()`, which stringifies its number
  // verbatim: a non-finite/non-number count (NaN/Infinity/string/object
  // from a malformed import result, or a registry entry seeded directly)
  // must read as 0, never "NaN playlists" (or a throwing toString).
  const safeSummaryCount = (value: unknown): number => {
    try {
      return typeof value === 'number' && Number.isFinite(value) ? Math.max(0, Math.floor(value)) : 0;
    } catch { return 0; }
  };
  // Per-field string-list sanitizer: a throwing index/iterator read discards
  // ONLY this list ([]), never the whole summary; null/non-string/empty
  // (whitespace-only included) and duplicate entries are dropped.
  const safeStringList = (value: unknown): string[] => {
    try {
      if (!Array.isArray(value)) return [];
      const out: string[] = [];
      const seen = new Set<string>();
      for (const entry of value) {
        if (typeof entry !== 'string' || rustTrim(entry) === '') continue;
        if (seen.has(entry)) continue;
        seen.add(entry);
        out.push(entry);
      }
      return out;
    } catch { return []; }
  };
  // Validate before storing: a malformed import result (non-array
  // missingWorkshopIds/refreshFailures, hostile entries/getters) must
  // never enter the shared registry, where every later render would
  // read it. Arrays are snapshotted to plain string lists; a non-object
  // summary CLEARS any prior summary instead of leaving a stale one
  // standing over this restore.
  const setSummary = (next: BackupImportSummary | null, snapshot?: { settings: unknown; hotkeysSkipped: unknown; autostartSkipped: unknown; refreshFailures?: unknown }) => {
    if (next === null) { setSettingsBusy({ backupSummary: null }); return; }
    try {
      // An array is not a summary: storing its (absent) fields would plant a
      // bogus all-zero "Restored 0 playlists…" summary over a malformed result.
      // Clear any PRIOR summary instead: leaving it standing would keep
      // showing an earlier restore's "Restored …" banner over this one.
      if (!next || typeof next !== 'object' || Array.isArray(next)) { setSettingsBusy({ backupSummary: null }); return; }
      // Per-field guarded reads (no spread): a throwing/changing getter on
      // one field must not lose the whole summary, and the three snapshot
      // fields (when the caller took a single guarded snapshot before this
      // call) are stored from THAT snapshot — never re-read here.
      const readField = (field: string): unknown => {
        try { return (next as unknown as Record<string, unknown>)[field]; } catch { return undefined; }
      };
      const sanitized = {
        settings: (snapshot ? snapshot.settings : readField('settings')) === true,
        hotkeysSkipped: (snapshot ? snapshot.hotkeysSkipped : readField('hotkeysSkipped')) === true,
        autostartSkipped: (snapshot ? snapshot.autostartSkipped : readField('autostartSkipped')) === true,
        // Count fields validated finite: a malformed count must never
        // enter the shared registry (every later render pluralizes it).
        playlists: safeSummaryCount(readField('playlists')),
        favorites: safeSummaryCount(readField('favorites')),
        wallpapers: safeSummaryCount(readField('wallpapers')),
        missingWorkshopIds: safeStringList(readField('missingWorkshopIds')),
        // From the caller's single-read snapshot when provided (the toast
        // below uses that same snapshot) — never a second read of `next`.
        refreshFailures: safeStringList(snapshot && 'refreshFailures' in snapshot ? snapshot.refreshFailures : readField('refreshFailures')),
      } as BackupImportSummary;
      setSettingsBusy({ backupSummary: sanitized });
    } catch { /* malformed summary: store nothing for this restore */ }
  };
  // Settle focus recovery for the backup buttons: starting an export/import
  // disables BOTH buttons for the whole operation, dropping focus to
  // <body>. Record which button held focus and hand it back on settle
  // (heading fallback when the button unmounts/stays disabled). The
  // Download-missing button likewise disables for the batch and unmounts
  // on success — refocus it when it survives, else the heading.
  const exportBtnRef = useRef<HTMLButtonElement>(null);
  const importBtnRef = useRef<HTMLButtonElement>(null);
  const downloadMissingBtnRef = useRef<HTMLButtonElement>(null);
  const backupFocusKindRef = useRef<'export' | 'import' | 'missing' | null>(null);
  const backupBusyRenderRef = useRef(false);
  backupBusyRenderRef.current = busy;
  const focusSettingsHeading = () => document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]')?.focus();
  useBusyAwayCancels(
    backupBusyRenderRef,
    // Focus/pointer inside the restore CONFIRM modal is part of the import
    // flow, not an away move: clearing the kind there left the settle
    // (:478 effect below) with nothing to refocus — the modal closes back
    // to the still-disabled import button, which cannot re-record it.
    (target) => target instanceof Node && ([exportBtnRef.current, importBtnRef.current, downloadMissingBtnRef.current]
      .some((el) => !!el && el.contains(target))
      || !!(target instanceof Element && target.closest?.('[aria-modal="true"], .modal-backdrop, .confirm-dialog'))),
    (event) => {
      // The modal exemption must cover the UNCONDITIONAL wheel/scroll
      // away paths too, not only pointerdown/focusin (which already route
      // through isInside above): a wheel or scroll inside the restore
      // confirm modal — or any scroll landing while focus sits inside
      // it — is part of the import flow, not an away move. Clearing the
      // kind there left the settle with nothing to refocus.
      const target = event.target;
      if (target instanceof Element && target.closest?.('[aria-modal="true"], .modal-backdrop, .confirm-dialog')) return;
      const active = document.activeElement;
      if (active instanceof Element && active !== document.body && active.closest?.('[aria-modal="true"], .modal-backdrop, .confirm-dialog')) return;
      backupFocusKindRef.current = null;
    },
  );
  const prevBusyActionRef = useRef(busyAction);
  useEffect(() => {
    const wasBusyAction = prevBusyActionRef.current;
    prevBusyActionRef.current = busyAction;
    if (!wasBusyAction || busyAction !== null) return;
    const kind = backupFocusKindRef.current;
    if (kind === 'missing') return; // owned by the downloadingMissing settle below
    backupFocusKindRef.current = null;
    if (!kind || document.activeElement !== document.body) return;
    const btn = kind === 'export' ? exportBtnRef.current : importBtnRef.current;
    if (btn && !btn.disabled) btn.focus();
    else focusSettingsHeading();
  }, [busyAction]);
  const prevDownloadingMissingRef = useRef(downloadingMissing);
  useEffect(() => {
    const wasDownloading = prevDownloadingMissingRef.current;
    prevDownloadingMissingRef.current = downloadingMissing;
    if (!wasDownloading || downloadingMissing) return;
    if (backupFocusKindRef.current !== 'missing') return;
    backupFocusKindRef.current = null;
    if (document.activeElement !== document.body) return;
    const btn = downloadMissingBtnRef.current;
    if (btn && !btn.disabled) btn.focus();
    else focusSettingsHeading();
  }, [downloadingMissing]);
  const backupBtnBlur = (kind: 'export' | 'import' | 'missing') => (event: React.FocusEvent) => {
    if (backupBusyRenderRef.current) return;
    if (backupFocusKindRef.current === kind
      && !(event.relatedTarget instanceof Node && (event.currentTarget as HTMLElement).contains(event.relatedTarget))) {
      backupFocusKindRef.current = null;
    }
  };
  // Reconcile the restore summary against the CURRENT library: a wallpaper
  // downloaded manually since the restore (or completed by a download whose
  // event has landed) is no longer missing, even though the summary still
  // lists it — offering Download again would re-download (or resurrect) it.
  const wallpapers = useAppStore((s) => s.wallpapers);
  // Presence is judged ONLY against the current library (an installed check,
  // like WorkshopPreviewModal's): a stale COMPLETED download record must not
  // count as present — after a delete+restore the wallpaper is missing from
  // the library again even though its old completed download still sits in
  // downloadsById, and counting it would hide the Download-missing offer.
  // Canonical presence keys (db.rs `canonical_workshop_wallpaper_id`
  // parity): Rust-trimmed spelling, the `workshop:`-prefixed/bare
  // equivalents, and for numeric ids the leading-zero-stripped canonical
  // form — so "123", "00123", "workshop:123" and " workshop:00123 " all
  // name the same wallpaper.
  const presenceKeysFor = (value: unknown): string[] => {
    try {
      if (typeof value !== 'string') return [];
      const trimmed = rustTrim(value);
      if (!trimmed) return [];
      const keys = new Set<string>([trimmed]);
      const bare = trimmed.startsWith('workshop:') ? trimmed.slice('workshop:'.length) : trimmed;
      if (bare) keys.add(bare);
      if (!trimmed.startsWith('workshop:')) keys.add(`workshop:${trimmed}`);
      if (bare && /^[0-9]+$/.test(bare)) keys.add(`workshop:${bare.replace(/^0+/, '') || '0'}`);
      return [...keys];
    } catch { return []; }
  };
  const canonicalPresenceKey = (value: unknown): string | null => {
    try {
      if (typeof value !== 'string') return null;
      const trimmed = rustTrim(value);
      if (!trimmed) return null;
      const bare = trimmed.startsWith('workshop:') ? trimmed.slice('workshop:'.length) : trimmed;
      if (bare && /^[0-9]+$/.test(bare)) return `workshop:${bare.replace(/^0+/, '') || '0'}`;
      // Non-numeric ids dedupe on the BARE spelling too: "abc" and
      // "workshop:abc" name the same wallpaper, so they must share one
      // canonical key or the missing-list dedupe keeps both.
      return bare || trimmed;
    } catch { return null; }
  };
  // Guarded presence walk: a non-array list, null/foreign entries, or a
  // throwing iterator/index degrades to "not present" (keeping any prefix
  // already collected) instead of throwing render; each id field is read
  // once per entry.
  const presentIdsFromWallpapers = (list: unknown): Set<string> => {
    const present = new Set<string>();
    try {
      if (!Array.isArray(list)) return present;
      for (const w of list) {
        try {
          if (!w || typeof w !== 'object') continue;
          const workshopId: unknown = (w as { workshopId?: unknown }).workshopId;
          for (const k of presenceKeysFor(workshopId)) present.add(k);
        } catch { /* skip this entry's workshopId */ }
        try {
          const wallpaperId: unknown = (w as { wallpaperId?: unknown } | null)?.wallpaperId;
          for (const k of presenceKeysFor(wallpaperId)) present.add(k);
        } catch { /* skip this entry's wallpaperId */ }
      }
    } catch { /* throwing iteration: keep the collected prefix */ }
    return present;
  };
  // Memoized by the wallpapers ARRAY IDENTITY: the presence walk is O(n)
  // per render otherwise, and the store replaces the array wholesale on
  // every library change, so identity is the correct cache key.
  const presentWorkshopIds = useMemo(() => presentIdsFromWallpapers(wallpapers), [wallpapers]);
  // Single guarded snapshot of the whole summary, taken ONCE before render:
  // every field is read exactly once through the safe helpers (a throwing/
  // changing getter can neither throw the render nor make two lines of it
  // disagree about one field), and every later derivation/render reads only
  // this plain snapshot — never the raw registry object again.
  const summarySnapshot = ((): {
    settings: boolean;
    playlists: number;
    favorites: number;
    wallpapers: number;
    hotkeysSkipped: boolean;
    autostartSkipped: boolean;
    missingWorkshopIds: string[];
    refreshFailures: string[];
  } | null => {
    try {
      if (!summary || typeof summary !== 'object' || Array.isArray(summary)) return null;
      const readField = (field: string): unknown => {
        try { return (summary as unknown as Record<string, unknown>)[field]; } catch { return undefined; }
      };
      const settingsRaw: unknown = readField('settings');
      const hotkeysSkippedRaw: unknown = readField('hotkeysSkipped');
      const autostartSkippedRaw: unknown = readField('autostartSkipped');
      return {
        settings: settingsRaw === true,
        playlists: safeSummaryCount(readField('playlists')),
        favorites: safeSummaryCount(readField('favorites')),
        wallpapers: safeSummaryCount(readField('wallpapers')),
        hotkeysSkipped: hotkeysSkippedRaw === true,
        autostartSkipped: autostartSkippedRaw === true,
        missingWorkshopIds: safeStringList(readField('missingWorkshopIds')),
        refreshFailures: safeStringList(readField('refreshFailures')),
      };
    } catch { return null; }
  })();
  const summaryMissingIds: string[] = summarySnapshot?.missingWorkshopIds ?? [];
  const missingWorkshopIds: string[] = (() => {
    const out: string[] = [];
    const seenCanonical = new Set<string>();
    for (const id of summaryMissingIds) {
      try {
        if (typeof id !== 'string' || !id) continue;
        if (presenceKeysFor(id).some((k) => presentWorkshopIds.has(k))) continue;
        const canon = canonicalPresenceKey(id);
        if (canon) {
          if (seenCanonical.has(canon)) continue;
          seenCanonical.add(canon);
        }
        out.push(id);
      } catch { /* skip this entry */ }
    }
    return out;
  })();
  // Refresh-failure names for the summary render: from the same single
  // guarded snapshot above (never a second read of the raw summary).
  const summaryRefreshFailures: string[] = summarySnapshot?.refreshFailures ?? [];

  // Download-missing button unmount successor: the button unmounts when
  // the missing list empties EXTERNALLY too (a wallpaper downloaded or
  // restored by another surface becomes present, so the derived list hits
  // 0 with no `downloadingMissing` batch ever running) — the settle effect
  // for OUR batch above never fires on that path, and a focused button's
  // unmount would strand focus on <body>. When the list transitions
  // non-empty -> empty while the 'missing' focus record stands, hand
  // focus to the settings heading successor (the batch settle above may
  // consume the same record first when both land together; it runs
  // first by declaration order).
  const prevMissingCountRef = useRef(missingWorkshopIds.length);
  useEffect(() => {
    const prevCount = prevMissingCountRef.current;
    prevMissingCountRef.current = missingWorkshopIds.length;
    if (prevCount === 0 || missingWorkshopIds.length > 0) return;
    if (backupFocusKindRef.current !== 'missing') return;
    backupFocusKindRef.current = null;
    if (document.activeElement !== document.body) return;
    focusSettingsHeading();
  }, [missingWorkshopIds.length]);

  const doExport = async () => {
    // Synchronous re-entry recheck against the live registry (like
    // downloadMissing): the rendered busy flags can lag a first click that
    // has already claimed an action in the same tick, and a second
    // activation in that window must not start a duplicate export.
    const liveBusyExport = getSettingsBusyState();
    if (downloadingMissing || disabled || playlistsBusyAny || isAnyPlaylistsBusy() || liveBusyExport.downloadingMissing || liveBusyExport.backupAction !== null || liveBusyExport.installing || liveBusyExport.savingCount > 0) return;
    try {
      // Claims INSIDE the try, releases per-leg guarded in finally: a
      // throwing claim leg must not strand the other leg (previously a
      // throw from the playlists claim left backupAction stuck forever,
      // and a throw from the first release leg skipped the second).
      setBusyAction('export');
      // Hold the shared playlists-busy registry for the whole export (dialog +
      // write), like a restore: a playlist save/import/delete started mid-export
      // would make the captured file inconsistent with the library it claims.
      setPlaylistsBusy({ importingPlaylists: true });
      const path: unknown = await saveDialog({ defaultPath: 'truongpaper-backup.json', filters: BACKUP_FILTER, title: 'Save backup' });
      if (typeof path !== 'string' || rustTrim(path) === '') return;
      await exportBackup(path);
      toast.success('Backup saved');
    } catch (err) { toast.error(err, 'Could not save the backup'); }
    finally {
      try { setPlaylistsBusy({ importingPlaylists: false }); } catch { /* guarded release leg */ }
      try { setBusyAction(null); } catch { /* guarded release leg */ }
    }
  };
  const doImport = async () => {
    // A backup restore replaces playlists wholesale: refuse while a
    // playlist save/import/delete is in flight, and hold the shared
    // playlists-busy registry for the whole restore (dialog + confirm +
    // import) so none can start mid-restore and race it.
    // Synchronous re-entry recheck against the live registry (like
    // downloadMissing): a same-tick second activation whose rendered flags
    // still lag the first claim must not start a duplicate restore.
    const liveBusyImport = getSettingsBusyState();
    if (downloadingMissing || disabled || playlistsBusyAny || isAnyPlaylistsBusy() || liveBusyImport.downloadingMissing || liveBusyImport.backupAction !== null || liveBusyImport.installing || liveBusyImport.savingCount > 0) return;
    try {
      // Claims inside the try + per-leg guarded releases in finally (see
      // doExport): a throwing claim/release leg never strands the other.
      setBusyAction('import');
      setPlaylistsBusy({ importingPlaylists: true });
      const picked: unknown = await openDialog({ multiple: false, directory: false, filters: BACKUP_FILTER, title: 'Restore from backup' });
      const path: unknown = (() => { try { return Array.isArray(picked) ? picked[0] : picked; } catch { return undefined; } })();
      if (typeof path !== 'string' || rustTrim(path) === '') return;
      if (!await confirmAction('Restore from this backup?', 'Restore', 'Your current settings and playlists are replaced by the ones in the file.')) return;
      // Pre-import load-failure snapshot, each flag read once safely: the
      // partial-restore determination below (loadFailed OR playlistsLoaded
      // false OR albumsLoadFailed OR presetsLoadFailed) is compared
      // against THIS snapshot, so a failure that already stood before the
      // restore is not blamed on it, and only a slice the restore's own
      // refresh newly failed to land counts as partial.
      const storeLoadFlagsSnapshot = (): { loadFailed: boolean | undefined; playlistsLoaded: boolean | undefined; albumsLoadFailed: boolean | undefined; presetsLoadFailed: boolean | undefined } => {
        let state: unknown;
        try { state = useAppStore.getState(); } catch { state = undefined; }
        const readFlag = (field: string): boolean | undefined => {
          try {
            const value: unknown = state && typeof state === 'object' ? (state as Record<string, unknown>)[field] : undefined;
            return typeof value === 'boolean' ? value : undefined;
          } catch { return undefined; }
        };
        return {
          loadFailed: readFlag('loadFailed'),
          playlistsLoaded: readFlag('playlistsLoaded'),
          albumsLoadFailed: readFlag('albumsLoadFailed'),
          presetsLoadFailed: readFlag('presetsLoadFailed'),
        };
      };
      const preImportLoadFlags = storeLoadFlagsSnapshot();
      const restored = await importBackup(path);
      // Single guarded snapshot of the restored fields BEFORE setSummary
      // (and before the catch can claim a throwing read as a failed
      // restore): each field is read once, safely, and both the stored
      // summary and the skipped-toast below use this snapshot — never a
      // second, possibly throwing/changing, read of `restored`.
      const readRestoredField = (field: string): unknown => {
        try { return restored && typeof restored === 'object' ? (restored as unknown as Record<string, unknown>)[field] : undefined; } catch { return undefined; }
      };
      const restoredSnapshot = {
        settings: readRestoredField('settings'),
        hotkeysSkipped: readRestoredField('hotkeysSkipped'),
        autostartSkipped: readRestoredField('autostartSkipped'),
        // Refresh failures included in the SAME single-read snapshot: the
        // stored summary (via setSummary's snapshot) and the toast below
        // both use it — never a second read of `restored.refreshFailures`.
        refreshFailures: safeStringList(readRestoredField('refreshFailures')),
      };
      setSummary(restored, restoredSnapshot);
      const skipped: string[] = [];
      if (restoredSnapshot.settings !== true) skipped.push('settings were not restored');
      if (restoredSnapshot.hotkeysSkipped === true) skipped.push('keyboard shortcuts were skipped');
      if (restoredSnapshot.autostartSkipped === true) skipped.push('launch at login was skipped');
      const restoredRefreshFailures: string[] = restoredSnapshot.refreshFailures;
      if (restoredRefreshFailures.length > 0) {
        skipped.push(`${plural(restoredRefreshFailures.length, 'display')} could not be refreshed (${restoredRefreshFailures.join(', ')})`);
      }
      // The restore landed but its follow-up refresh may have failed: the
      // store keeps the failure standing (importBackup swallows the refresh
      // rejection so the summary survives). A fresh guarded snapshot at
      // settle — loadFailed, playlistsLoaded false, albumsLoadFailed, or
      // presetsLoadFailed — compared against the pre-import snapshot
      // above turns a NEWLY failed reload slice into partial-restore
      // wording instead of a full-success toast over data the app could
      // not reload.
      const freshLoadFlags = storeLoadFlagsSnapshot();
      const reloadNewlyFailed =
        (freshLoadFlags.loadFailed === true && preImportLoadFlags.loadFailed !== true)
        || (freshLoadFlags.playlistsLoaded === false && preImportLoadFlags.playlistsLoaded !== false)
        || (freshLoadFlags.albumsLoadFailed === true && preImportLoadFlags.albumsLoadFailed !== true)
        || (freshLoadFlags.presetsLoadFailed === true && preImportLoadFlags.presetsLoadFailed !== true);
      if (reloadNewlyFailed) skipped.push('the restored data could not be reloaded');
      if (skipped.length > 0) toast.error(new Error(`Backup restored, but ${skipped.join(' and ')}.`), 'Partial restore');
      else toast.success('Backup restored');
    } catch (err) { toast.error(err, 'Could not restore the backup'); }
    finally {
      try { setPlaylistsBusy({ importingPlaylists: false }); } catch { /* guarded release leg */ }
      try { setBusyAction(null); } catch { /* guarded release leg */ }
    }
  };
  const downloadMissing = async () => {
    // Synchronous re-entry recheck against the live registry (like
    // doExport/doImport's guards): the rendered busy flags can lag a
    // first click that has already claimed the batch, and a second
    // activation in that window must not start a duplicate batch.
    const liveBusy = getSettingsBusyState();
    if (!summary || downloadingMissing || busy || disabled || liveBusy.downloadingMissing || liveBusy.backupAction !== null || liveBusy.installing || liveBusy.savingCount > 0) return;
    // Each download resolves only when it is finished, so say so up front.
    setDownloadingMissing(true);
    const ids = missingWorkshopIds;
    toast.info(`Downloading ${plural(ids.length, 'wallpaper')}. Progress shows in Library.`);
    let done = 0;
    let failure: unknown = null;
    // Separate boolean sentinel: a falsy rejection (null/undefined/''/0)
    // still counts as a batch failure for the error toast below.
    let hasFailure = false;
    const downloaded = new Set<string>();
    const alreadyPresent = new Set<string>();
    // Fresh-library presence recheck, per id at worker pull time: an id
    // that became present after the render snapshot (downloaded/restored
    // elsewhere mid-batch) must not be pulled again.
    const isPresentNow = (id: string): boolean => {
      try {
        const freshList: unknown = useAppStore.getState().wallpapers;
        const present = presentIdsFromWallpapers(freshList);
        return presenceKeysFor(id).some((k) => present.has(k));
      } catch { return false; }
    };
    // An id already downloading elsewhere (Library/Workshop surfaces) must
    // not be started a second time by this batch: its progress is already
    // visible there. Guarded per-entry reads (null map/entry, throwing
    // state/workshopId getters read as "not downloading"); the map key and
    // the entry's own workshopId are both consulted under the same
    // presence/canonical keys.
    const isDownloadingNow = (id: string): boolean => {
      try {
        const map: unknown = useAppStore.getState().downloadsById;
        if (!map || typeof map !== 'object') return false;
        const keys = presenceKeysFor(id);
        for (const k of keys) {
          try {
            const entry: unknown = (map as Record<string, unknown>)[k];
            if (entry && typeof entry === 'object') {
              const state: unknown = (entry as { state?: unknown }).state;
              if (state === 'downloading') return true;
            }
          } catch { /* skip this key */ }
        }
        const canon = canonicalPresenceKey(id);
        if (!canon) return false;
        let values: unknown[];
        try { values = Object.values(map as Record<string, unknown>); } catch { return false; }
        for (const entry of values) {
          try {
            if (!entry || typeof entry !== 'object') continue;
            const entryId: unknown = (entry as { workshopId?: unknown }).workshopId;
            if (canonicalPresenceKey(entryId) !== canon) continue;
            const state: unknown = (entry as { state?: unknown }).state;
            if (state === 'downloading') return true;
          } catch { /* skip this entry */ }
        }
        return false;
      } catch { return false; }
    };
    try {
      // Concurrency cap: a restored backup can list up to ~10k missing
      // wallpapers, and starting them all at once (an unbounded
      // Promise.all) would flood the backend with simultaneous downloads.
      // A small fixed worker pool pulls the next id as each download
      // finishes — tallies, per-id cancelling-mark clearing and cancel
      // (silent) semantics are unchanged, and progress for every started
      // download shows in Library meanwhile.
      const CONCURRENCY = 6;
      let cursor = 0;
      const workers = Array.from({ length: Math.min(CONCURRENCY, ids.length) }, async () => {
        while (cursor < ids.length) {
          const id = ids[cursor];
          cursor += 1;
          // Only an id that is PRESENT now counts as landed for the finally
          // removal below. An id merely downloading elsewhere stays on the
          // missing list until it actually lands (it may still fail there).
          if (isPresentNow(id)) { alreadyPresent.add(id); continue; }
          if (isDownloadingNow(id)) { continue; }
          try {
            // Clear any stale Cancelling mark on download start (a cancel
            // that settled while no Library/Workshop surface was mounted).
            // Inside the per-id try: a throwing clear (hostile registry
            // listener) lands in the catch below as this id's failure and
            // the batch continues, instead of escaping the worker.
            clearDownloadCancelling(id);
            await downloadWorkshopItem(id); done += 1; downloaded.add(id);
          }
          catch (err) {
            // Guarded cancel check: isCancelMessage reads the error's
            // message/toString, which can throw on a hostile error value —
            // a throwing check must count as NOT cancelled (record the
            // failure), never escape the worker and strand the batch.
            let cancelled = false;
            try { cancelled = isCancelMessage(err); } catch { cancelled = false; }
            if (!cancelled) { failure = err; hasFailure = true; }
          }
        }
      });
      await Promise.all(workers);
    } finally {
      setDownloadingMissing(false);
      if (downloaded.size > 0 || alreadyPresent.size > 0) {
        updateBackupSummary((prev) => {
          if (!prev) return prev;
          try {
            const prevIds: unknown = prev.missingWorkshopIds;
            const settledIds = safeStringList(prevIds);
            // Canonical-key removal: the stored list may carry a different
            // spelling of a landed id ("workshop:00123" vs "123" vs padded)
            // than the id this batch downloaded/found present — an exact
            // string match would leave that variant behind to be offered
            // for download again. Match on the shared canonical/presence
            // keys instead.
            const removalKeys = new Set<string>();
            for (const settledId of [...downloaded, ...alreadyPresent]) {
              const canon = canonicalPresenceKey(settledId);
              if (canon) removalKeys.add(canon);
              for (const k of presenceKeysFor(settledId)) removalKeys.add(k);
            }
            return {
              ...prev,
              missingWorkshopIds: settledIds.filter((id) => {
                const canon = canonicalPresenceKey(id);
                if (canon && removalKeys.has(canon)) return false;
                return !presenceKeysFor(id).some((k) => removalKeys.has(k));
              }),
            };
          } catch { return prev; }
        });
      }
    }
    if (done) toast.success(`Downloaded ${plural(done, 'wallpaper')}`);
    if (hasFailure) toast.error(failure, 'Some wallpapers could not be downloaded');
  };

  return (
    <>
      <SectionTitle>Backup & restore</SectionTitle>
      <div className="card" style={{ padding: 16 }}>
        <div className="view-subtitle" style={{ marginTop: 0, marginBottom: 12 }}>
          Settings, playlists and favorites in one file. Wallpaper files are not included.
        </div>
        <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
          <button type="button" ref={exportBtnRef} className="button" disabled={busy || downloadingMissing || disabled || playlistsBusyAny} aria-busy={busyAction === 'export'}
            onFocus={() => { backupFocusKindRef.current = 'export'; }} onBlur={backupBtnBlur('export')}
            onClick={() => { backupFocusKindRef.current = 'export'; void doExport(); }}><Download size={14} /> {busyAction === 'export' ? 'Saving backup…' : 'Save backup…'}</button>
          <button type="button" ref={importBtnRef} className="button" disabled={busy || downloadingMissing || disabled || playlistsBusyAny} aria-busy={busyAction === 'import'}
            onFocus={() => { backupFocusKindRef.current = 'import'; }} onBlur={backupBtnBlur('import')}
            onClick={() => { backupFocusKindRef.current = 'import'; void doImport(); }}><Upload size={14} /> {busyAction === 'import' ? 'Restoring…' : 'Restore from backup…'}</button>
        </div>
        {summarySnapshot && (
          <div className="backup-summary" role="status">
            <div>Restored {summarySnapshot.settings ? 'settings, ' : ''}{plural(summarySnapshot.playlists, 'playlist')}, {plural(summarySnapshot.favorites, 'favorite')} and {plural(summarySnapshot.wallpapers, 'wallpaper')}.</div>
            {!summarySnapshot.settings && <div>Settings were not restored from this backup.</div>}
            {summarySnapshot.hotkeysSkipped && <div>Keyboard shortcuts could not be registered and were skipped.</div>}
            {summarySnapshot.autostartSkipped && <div>Launch at login could not be registered and was skipped.</div>}
            {summaryRefreshFailures.length > 0 && <div>{plural(summaryRefreshFailures.length, 'display')} could not be refreshed ({summaryRefreshFailures.join(', ')}) and {summaryRefreshFailures.length === 1 ? 'keeps' : 'keep'} showing the previous wallpaper.</div>}
            {missingWorkshopIds.length > 0 && (
              <div className="backup-missing">
                <span>{plural(missingWorkshopIds.length, 'Workshop wallpaper')} {missingWorkshopIds.length === 1 ? 'is' : 'are'} not on this computer.</span>
                <button type="button" ref={downloadMissingBtnRef} className="button button-primary" disabled={downloadingMissing || busy || disabled}
                  onFocus={() => { backupFocusKindRef.current = 'missing'; }} onBlur={backupBtnBlur('missing')}
                  onClick={() => { backupFocusKindRef.current = 'missing'; void downloadMissing(); }}>
                  {downloadingMissing ? 'Downloading…' : `Download missing (${missingWorkshopIds.length})`}
                </button>
              </div>
            )}
          </div>
        )}
      </div>
    </>
  );
};

export const SettingsView: React.FC = () => {
  const settings = useAppStore((s) => s.settings);
  const loadFailed = useAppStore((s) => s.loadFailed);
  const refreshAll = useAppStore((s) => s.refreshAll);
  const store = useAppStore((s) => s.updateSettings);
  // The save counter lives in the module registry with the other busy flags:
  // a tab switch mid-save keeps every control gated on return (and the
  // hotkey form's save routes through the same counter).
  // A backup restore replaces settings wholesale, so nothing else may write settings meanwhile.
  // Subscribed to the module registry (not just read on mount) so a tab switch
  // away and back — including busy flags cleared while this view was gone —
  // is reflected immediately.
  const busyState = useSettingsBusy();
  const saving = busyState.savingCount > 0;
  const backupBusy = busyState.backupAction !== null || busyState.downloadingMissing;
  const installing = busyState.installing;
  const setInstalling = (value: boolean) => setSettingsBusy({ installing: value });
  const bumpSaving = bumpSavingCount;
  const controlsDisabled = saving || backupBusy || installing;
  /** Every change says it was saved, or why it was not. Controls stay disabled while it saves. */
  const updateSettings = (partial: Partial<AppSettings>) => {
    // A backup restore replaces settings wholesale: block save handlers here
    // too (not just via disabled controls) so no write can race the restore.
    if (isBackupImporting()) {
      toast.error(new Error('A backup is being restored — wait for it to finish before changing settings'), 'Could not save');
      return Promise.resolve();
    }
    // Live recheck of the FULL controlsDisabled busy set (savingCount /
    // installing / backupAction / downloadingMissing): the rendered flags
    // can lag a same-tick claim, and a stale-render handler must not slip
    // a second write past the first (mirrors the rendered disabled state).
    const liveBusyUpdate = getSettingsBusyState();
    if (liveBusyUpdate.savingCount > 0 || liveBusyUpdate.installing || liveBusyUpdate.backupAction !== null || liveBusyUpdate.downloadingMissing) {
      toast.error(new Error('Another settings change is in progress — wait for it to finish before changing settings'), 'Could not save');
      return Promise.resolve();
    }
    bumpSavingCount(1);
    // Promise-normalize the store call (synchronous call preserved): a
    // synchronous throw (a throwing/missing store action) must land in
    // the error toast below with the saving count decremented in the
    // finally — otherwise it escapes the click AFTER the bump, stranding
    // savingCount > 0 and every settings control disabled forever.
    let savePromise: Promise<void>;
    try { savePromise = Promise.resolve(store(partial)); }
    catch (err) { savePromise = Promise.reject(err); }
    return savePromise
      .then(() => toast.success('Saved'), (err) => toast.error(err, 'Could not save'))
      .finally(() => bumpSavingCount(-1));
  };
  /** Restore gate for the hotkey form's own save path (which does its own
   *  status/toast, so it cannot reuse the toasting wrapper above): reject
   *  while a backup restore is replacing settings wholesale. */
  const saveHotkeysGated = (partial: Partial<AppSettings>): Promise<void> => {
    if (isBackupImporting()) {
      return Promise.reject(new Error('A backup is being restored — wait for it to finish before changing settings'));
    }
    return store(partial);
  };
  const openSteamAuthModal = useAppStore((s) => s.openSteamAuthModal);
  const steamLogout = useAppStore((s) => s.steamLogout);
  const steamAccount = useAppStore((s) => s.steamAccount);

  const [version, setVersion] = useState<string | null>(null);
  const [update, setUpdate] = useState<AvailableUpdate | null>(availableUpdate());
  // Check/install message, busy flag and download progress live in the module
  // registry, so leaving the tab mid-check or mid-download and returning
  // shows the still-running state instead of defaults.
  const updateMsg = busyState.updateMsg;
  const checking = busyState.checking;
  const progress = busyState.progress;
  // Download percent clamped 0..100 on finite-guarded scalars: a hostile
  // progress value (downloaded > total, negative, NaN/Infinity, non-number)
  // must never render a percent outside 0..100 (or NaN%).
  const progressDownloaded = ((): number => {
    try {
      const raw: unknown = progress?.downloaded;
      return typeof raw === 'number' && Number.isFinite(raw) && raw > 0 ? raw : 0;
    } catch { return 0; }
  })();
  const progressTotal = ((): number | null => {
    try {
      const raw: unknown = progress?.total;
      return typeof raw === 'number' && Number.isFinite(raw) && raw > 0 ? raw : null;
    } catch { return null; }
  })();
  const progressPercent = progressTotal !== null
    ? Math.min(100, Math.max(0, Math.round((progressDownloaded / progressTotal) * 100)))
    : 0;
  // Settle focus recovery for Check/Install: activating either disables it
  // (checking/installing/progress), dropping focus to <body>. Record which
  // held focus and hand it back on settle (the other update button, then
  // the heading, when its own stays disabled/unmounted).
  const checkBtnRef = useRef<HTMLButtonElement>(null);
  const installBtnRef = useRef<HTMLButtonElement>(null);
  const updateFocusKindRef = useRef<'check' | 'install' | null>(null);
  const updateBusyRenderRef = useRef(false);
  updateBusyRenderRef.current = checking || installing || !!progress;
  const focusSettingsHeadingMain = () => document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]')?.focus();
  useBusyAwayCancels(
    updateBusyRenderRef,
    (target) => target instanceof Node && [checkBtnRef.current, installBtnRef.current]
      .some((el) => !!el && el.contains(target)),
    () => { updateFocusKindRef.current = null; },
  );
  const prevCheckingRef = useRef(checking);
  useEffect(() => {
    const wasChecking = prevCheckingRef.current;
    prevCheckingRef.current = checking;
    if (!wasChecking || checking || updateFocusKindRef.current !== 'check') return;
    updateFocusKindRef.current = null;
    if (document.activeElement !== document.body) return;
    const btn = checkBtnRef.current;
    if (btn && !btn.disabled) btn.focus();
    else if (installBtnRef.current && !installBtnRef.current.disabled) installBtnRef.current.focus();
    else focusSettingsHeadingMain();
  }, [checking]);
  const prevInstallBusyRef = useRef(installing || !!progress);
  useEffect(() => {
    // Install busy spans installing AND progress: settle is when both clear.
    const busyNow = installing || !!progress;
    const wasBusy = prevInstallBusyRef.current;
    prevInstallBusyRef.current = busyNow;
    if (!wasBusy || busyNow) return;
    if (updateFocusKindRef.current !== 'install') return;
    updateFocusKindRef.current = null;
    if (document.activeElement !== document.body) return;
    const btn = installBtnRef.current;
    if (btn && !btn.disabled) btn.focus();
    else if (checkBtnRef.current && !checkBtnRef.current.disabled) checkBtnRef.current.focus();
    else focusSettingsHeadingMain();
  }, [installing, progress]);
  const updateBtnBlur = (kind: 'check' | 'install') => (event: React.FocusEvent) => {
    if (updateBusyRenderRef.current) return;
    if (updateFocusKindRef.current === kind
      && !(event.relatedTarget instanceof Node && (event.currentTarget as HTMLElement).contains(event.relatedTarget))) {
      updateFocusKindRef.current = null;
    }
  };
  // Sign out unmounts on logout: land focus on the Sign in button (its
  // successor in the same slot) when the focused Sign out disappears.
  const signInBtnRef = useRef<HTMLButtonElement>(null);
  const signOutHadFocusRef = useRef(false);
  // Load-failed Retry focus record: clicking/focusing Retry while settings
  // are null, then settings ARRIVE, unmounts that button — its successor is
  // the settings heading. Recorded HERE (above the early return, so the
  // arrival effect below runs on the settings transition).
  const loadRetryHadFocusRef = useRef(false);
  const prevHasSettingsRef = useRef(!!settings);
  useEffect(() => {
    const hadSettings = prevHasSettingsRef.current;
    prevHasSettingsRef.current = !!settings;
    if (hadSettings || !settings) return;
    const hadFocus = loadRetryHadFocusRef.current;
    loadRetryHadFocusRef.current = false;
    if (!hadFocus) return;
    if (document.activeElement !== document.body) return;
    focusSettingsHeadingMain();
  }, [settings]);
  const prevSteamAccountRef = useRef(steamAccount);
  useEffect(() => {
    const prevAccount = prevSteamAccountRef.current;
    prevSteamAccountRef.current = steamAccount;
    if (prevAccount === steamAccount) return;
    // Any account change ends the sign-out episode's record: a truthy→truthy
    // switch (or a fresh sign-in) must not leave a stale had-focus that a
    // later, unrelated sign-out (never focused) would pair with. Only the
    // exact truthy→null transition below consumes it for the refocus.
    const hadFocus = signOutHadFocusRef.current;
    signOutHadFocusRef.current = false;
    if (!prevAccount || steamAccount || !hadFocus) return;
    if (document.activeElement !== document.body) return;
    const btn = signInBtnRef.current;
    if (btn && !btn.disabled) btn.focus();
    else focusSettingsHeadingMain();
  }, [steamAccount]);

  useEffect(() => {
    let alive = true;
    appVersion()
      .then((v) => alive && setVersion(v))
      .catch(() => alive && setVersion(null));
    const off = onUpdateChange(setUpdate);
    return () => {
      alive = false;
      off();
    };
  }, []);

  // Update-check sequencing token: a check resolution landing after an
  // install started (or after a newer check) is stale and must be discarded
  // entirely — it must not overwrite the install's message/progress or flip
  // the checking flag under it. Install bumps the token to invalidate any
  // in-flight check and clears checking itself.
  // (counter lives at module scope — see `sharedUpdateCheckSeq`)
  const runCheck = async () => {
    // Live entry guard (mirror runInstall's quiet refuse): a check already
    // running, or an install/download in flight, owns the update state —
    // a stale-render activation must not start a competing check.
    const liveBusyCheck = getSettingsBusyState();
    if (liveBusyCheck.checking || liveBusyCheck.installing || liveBusyCheck.backupAction !== null || liveBusyCheck.downloadingMissing) return;
    const seq = ++sharedUpdateCheckSeq;
    setSettingsBusy({ checking: true, updateMsg: null });
    try {
      const found = await checkForUpdate();
      if (seq !== sharedUpdateCheckSeq) return;
      setSettingsBusy({ updateMsg: found ? `TruongPaper ${found.version} is available` : 'You are on the latest version' });
    } catch (err) {
      if (seq !== sharedUpdateCheckSeq) return;
      setSettingsBusy({ updateMsg: safeErrorText(err) });
    } finally {
      if (seq === sharedUpdateCheckSeq) setSettingsBusy({ checking: false });
    }
  };

  const runInstall = async () => {
    // In-handler busy guard (the Install button is not disabled by every
    // busy kind — e.g. a settings save): recheck the live registry
    // synchronously at entry and refuse while a backup action, a
    // download-missing batch, an ordinary save, or an install already in
    // flight (same-tick duplicate) is running.
    const liveBusyInstall = getSettingsBusyState();
    if (liveBusyInstall.backupAction !== null || liveBusyInstall.downloadingMissing || liveBusyInstall.savingCount > 0 || liveBusyInstall.installing) return;
    sharedUpdateCheckSeq += 1;
    setInstalling(true);
    setSettingsBusy({ checking: false, updateMsg: 'Downloading update…' });
    try {
      await installUpdate((downloaded, total) => setSettingsBusy({ progress: { downloaded, total } }));
    } catch (err) {
      setSettingsBusy({ updateMsg: safeErrorText(err), progress: null });
    } finally {
      // Clear progress on success too (not only in the catch): a resolved
      // install that is about to restart must not leave a stale progress
      // value behind disabling the Install button (progress disables it).
      setSettingsBusy({ progress: null });
      setInstalling(false);
    }
  };

  if (!settings) {
    return (
      <div className="settings-view">
        <ViewHeader title="Settings" />
        {loadFailed ? (
          <div role="status" style={{ fontSize: 13, color: 'var(--text-muted)' }}>
            Could not load your settings.
            <button type="button" className="button" style={{ marginLeft: 10 }}
              onFocus={() => { loadRetryHadFocusRef.current = true; }}
              onBlur={(event) => {
                const related = event.relatedTarget;
                if (!(related instanceof Node && event.currentTarget.contains(related))) loadRetryHadFocusRef.current = false;
              }}
              onClick={() => { loadRetryHadFocusRef.current = true; void refreshAll().catch(() => {}); }}>Retry</button>
          </div>
        ) : (
          <div style={{ fontSize: 13, color: 'var(--text-muted)' }}>Loading settings…</div>
        )}
      </div>
    );
  }

  // Guarded fpsCap conversion: only string / finite-number primitives
  // stringify (the shapes the picker values can take); a throwing getter,
  // a hostile toString, or a non-finite/object/symbol value degrades to
  // the '60' default instead of throwing out of render.
  const fpsCapValue = ((): string => {
    try {
      const raw: unknown = settings.fpsCap;
      if (typeof raw === 'string') return raw;
      if (typeof raw === 'number' && Number.isFinite(raw)) return String(raw);
      return '60';
    } catch { return '60'; }
  })();

  return (
    <div className="settings-view">
      <ViewHeader title="Settings" subtitle={version ? `TruongPaper v${version}` : undefined} />

      <SectionTitle>Performance</SectionTitle>
      <div className="card" style={{ padding: 16 }}>
        <div style={{ fontSize: 13, marginBottom: 2 }}>Animation smoothness</div>
        <div className="view-subtitle" style={{ marginTop: 0, marginBottom: 8 }}>Higher uses more power.</div>
        <SegmentedControl
          label="Animation smoothness"
          value={fpsCapValue}
          options={FPS_OPTIONS}
          disabled={controlsDisabled}
          onChange={(next) => void updateSettings({ fpsCap: parseFps(next) })}
        />
        <GpuPicker value={settings.renderGpu ?? 'auto'} disabled={controlsDisabled} onChange={(next) => void updateSettings({ renderGpu: next })} />
      </div>

      <SectionTitle>Smart pause</SectionTitle>
      <div className="card" style={{ padding: 16 }}>
        <ToggleRow
          label="Pause when a fullscreen app or game is active"
          checked={settings.pauseOnFullscreen}
          disabled={controlsDisabled}
          onChange={(next) => void updateSettings({ pauseOnFullscreen: next })}
        />
        <ToggleRow
          label="Pause when a window is maximized"
          checked={settings.pauseOnMaximized}
          disabled={controlsDisabled}
          onChange={(next) => void updateSettings({ pauseOnMaximized: next })}
        />
        <div style={{ fontSize: 13, marginBottom: 2 }}>When on battery or in Low Power Mode</div>

        <SegmentedControl
          label="When on battery or in Low Power Mode"
          // Legacy values map to their effective policy (see effectiveBatteryPolicy).
          value={effectiveBatteryPolicy(settings.batteryPolicy)}
          options={BATTERY_OPTIONS}
          disabled={controlsDisabled}
          onChange={(next) => void updateSettings({ batteryPolicy: next })}
        />
      </div>

      {/Win/.test(navigator.platform) && <>
        <SectionTitle>Windows color</SectionTitle>
        <div className="card" style={{ padding: 16 }}>
          <ToggleRow
            label="Match the accent color to the wallpaper"
            checked={settings.adjustWindowsColor ?? true}
            disabled={controlsDisabled}
            onChange={(next) => void updateSettings({ adjustWindowsColor: next })}
          />
        </div>
      </>}

      <SectionTitle>Startup</SectionTitle>
      <div className="card" style={{ padding: 16 }}>
        <ToggleRow
          label="Launch TruongPaper at login"
          checked={settings.launchAtLogin}
          disabled={controlsDisabled}
          onChange={(next) => void updateSettings({ launchAtLogin: next })}
        />
      </div>

      <GlobalShortcuts nextHotkey={settings.nextHotkey} pauseHotkey={settings.pauseHotkey} disabled={controlsDisabled} onSavingChange={bumpSaving} onSave={saveHotkeysGated} />

      <BackupSection disabled={installing || saving} />

      <SectionTitle>Steam account</SectionTitle>
      <div className="card" style={{ padding: 16, display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}>
        <div style={{ flex: '1 1 100%', fontSize: 13, color: 'var(--text-secondary)' }}>
          {steamAccount ? `Signed in as ${steamAccount}.` : 'Not signed in.'}
        </div>
        <button type="button" ref={signInBtnRef} className="button" disabled={backupBusy || installing} onClick={() => {
          // Live recheck: the rendered disabled flags can lag a same-tick
          // backup/install claim from another surface.
          const liveBusySteam = getSettingsBusyState();
          if (liveBusySteam.backupAction !== null || liveBusySteam.downloadingMissing || liveBusySteam.installing) return;
          openSteamAuthModal();
        }}>
          <LogIn size={14} /> {steamAccount ? 'Switch account' : 'Sign in to Steam'}
        </button>
        {steamAccount && (
          <button type="button" className="button" disabled={backupBusy || installing}
            onFocus={() => { signOutHadFocusRef.current = true; }}
            onBlur={(event) => {
              // Modal exemption: a blur into (or while) the sign-out confirm
              // dialog is opening is part of THIS flow, not a move away —
              // clearing the record there stranded the post-logout refocus
              // on <body>. The click handler clears the record itself on a
              // declined/gated/failed settle.
              const related = event.relatedTarget;
              if (related instanceof Element && related.closest?.('[aria-modal="true"], .modal-backdrop, .confirm-dialog')) return;
              if (!(related instanceof Node)) {
                try {
                  if (document.querySelector('[aria-modal="true"], .modal-backdrop, .confirm-dialog')) return;
                } catch { /* no dialog present: fall through to the clear */ }
              }
              // Mirror the sibling guards: a blur whose relatedTarget is not
              // inside this button — null (lost to <body>) included — is a
              // deliberate move away and clears the record. Keeping it on a
              // null blur let a later unrelated logout steal focus.
              if (!(related instanceof Node && event.currentTarget.contains(related))) signOutHadFocusRef.current = false;
            }}
            onClick={async () => {
            // Live recheck (backup/installing) before anything starts: a
            // stale-render click must not sign out mid-restore/install.
            const liveBusySignOut = getSettingsBusyState();
            if (liveBusySignOut.backupAction !== null || liveBusySignOut.downloadingMissing || liveBusySignOut.installing) return;
            signOutHadFocusRef.current = true;
            if (!await confirmAction('Sign out of Steam?', 'Sign out', 'You will need to sign in again to download Workshop wallpapers.')) {
              // Declined settle: the click-time record must not pair with a
              // later sign-out episode.
              signOutHadFocusRef.current = false;
              return;
            }
            // Re-recheck live after the confirm await: a backup/install
            // claimed while the dialog was up gates the sign-out too.
            const liveBusyAfterConfirm = getSettingsBusyState();
            if (liveBusyAfterConfirm.backupAction !== null || liveBusyAfterConfirm.downloadingMissing || liveBusyAfterConfirm.installing) {
              signOutHadFocusRef.current = false;
              return;
            }
            try {
              await steamLogout();
              // Logout success ends the sign-out episode's focus record: when
              // the account did NOT change (still signed in — a no-op/
              // mocked logout), the account-change effect never fires to
              // consume it, and the stale record would pair with a later
              // unrelated sign-out. When the account did clear, leave the
              // record for that effect's transition refocus to consume.
              // Success toast ONLY when the fresh account read proves the
              // account actually cleared: a resolved-but-no-op logout (still
              // signed in) or an unreadable account must not claim a
              // sign-out that never happened.
              let accountCleared = false;
              try {
                const liveAccount: unknown = useAppStore.getState().steamAccount;
                accountCleared = !liveAccount;
                if (liveAccount) signOutHadFocusRef.current = false;
              } catch { signOutHadFocusRef.current = false; }
              if (accountCleared) toast.success('Signed out of Steam');
            }
            catch (err) {
              // Failed logout settle: the account (and button) never left,
              // so the record ends here instead of pairing later.
              signOutHadFocusRef.current = false;
              toast.error(err);
            }
          }}>
            <LogOut size={14} /> Sign out
          </button>
        )}
      </div>

      <SectionTitle>Updates</SectionTitle>
      <div className="card" style={{ padding: 16 }}>
        <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}>
          <button type="button" ref={checkBtnRef} className="button" disabled={checking || backupBusy || installing}
            onFocus={() => { updateFocusKindRef.current = 'check'; }} onBlur={updateBtnBlur('check')}
            onClick={() => { updateFocusKindRef.current = 'check'; void runCheck(); }}>
            <RefreshCw size={14} /> {checking ? 'Checking…' : 'Check for Updates'}
          </button>
          {update && (
            <button type="button" ref={installBtnRef} className="button button-primary" disabled={checking || !!progress || backupBusy || installing || saving}
              onFocus={() => { updateFocusKindRef.current = 'install'; }} onBlur={updateBtnBlur('install')}
              onClick={() => { updateFocusKindRef.current = 'install'; void runInstall(); }}>
              <Download size={14} /> Install {update.version} & Restart
            </button>
          )}
          <span role="status" style={{ fontSize: 12, color: 'var(--text-secondary)' }}>{updateMsg}</span>
        </div>
        {update?.notes && (
          <pre style={{ whiteSpace: 'pre-wrap', fontSize: 12, color: 'var(--text-secondary)', fontFamily: 'var(--font-sans)', marginTop: 12 }}>
            {update.notes}
          </pre>
        )}
        {progress && (
          <div style={{ fontSize: 12, color: 'var(--text-secondary)', marginTop: 10 }}>
            {progressTotal !== null
              ? `${progressPercent}% downloaded`
              : `${Math.round(progressDownloaded / 1024)} KB downloaded`}
          </div>
        )}
      </div>
    </div>
  );
};
