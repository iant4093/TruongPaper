// src/components/views/SettingsView.tsx
// Settings: performance, power policy, startup, Steam account & signed auto-updates.
import React, { useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { Download, LogIn, LogOut, RefreshCw, Upload } from 'lucide-react';
import { open as openDialog, save as saveDialog } from '@tauri-apps/plugin-dialog';
import { errorMessage, isCancelMessage, useAppStore } from '../../store/useAppStore';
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
export const rustTrim = (s: string): string =>
  s.replace(/^[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+/, '')
    .replace(/[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+$/, '');
/** Rust `eq_ignore_ascii_case`: fold A–Z only, never Unicode-lowercase. */
const asciiFold = (s: string): string => s.replace(/[A-Z]/g, (c) => c.toLowerCase());

/** Busy flags (and the last backup summary) that survive this view unmounting on a
 *  tab switch (module state): an export/import/download/install started here keeps
 *  its busy mark when the user leaves and comes back, instead of the controls
 *  re-enabling mid-flight. Held as an external store (immutable snapshots swapped
 *  on every write, subscribers notified) so a remounted view reflects changes
 *  that landed while it was gone — e.g. a busy flag cleared by the still-running
 *  async work — instead of only ever reading the registry once on mount. */
interface SettingsBusyState {
  backupAction: 'export' | 'import' | null;
  downloadingMissing: boolean;
  installing: boolean;
  backupSummary: BackupImportSummary | null;
  /** Ordinary settings saves in flight (module-level, like the busy flags:
   *  a tab switch mid-save must not re-enable controls on return). */
  savingCount: number;
  /** Hotkey field draft + save status, lifted so unmounting mid-edit/mid-save
   *  does not lose the typed values or surface/failure state. `hotkeyDraft`
   *  null means "follow the saved props". */
  hotkeyDraft: { next: string; pause: string } | null;
  hotkeySaving: boolean;
  hotkeyStatus: { error: boolean; text: string } | null;
  /** Which in-flight/failed hotkey write the next prop echo belongs to, so
   *  the draft adoption can tell our own echo (settle) and a rejected save's
   *  revert (keep the attempted draft) from a genuine external replacement. */
  hotkeyProtection: { kind: 'self' | 'failed'; nextHotkey: string; pauseHotkey: string } | null;
  /** Last props the hotkey form reconciled against, registry-stored like the
   *  draft: a per-instance ref re-initializes on remount and would miss an
   *  external replacement that landed while the form was unmounted. */
  hotkeyPrevProps: { nextHotkey: string; pauseHotkey: string } | null;
  /** Update check/install progress, lifted for the same remount reason. */
  updateMsg: string | null;
  checking: boolean;
  progress: { downloaded: number; total: number | null } | null;
}
let settingsBusyState: SettingsBusyState = {
  backupAction: null,
  downloadingMissing: false,
  installing: false,
  backupSummary: null,
  savingCount: 0,
  hotkeyDraft: null,
  hotkeySaving: false,
  hotkeyStatus: null,
  hotkeyProtection: null,
  hotkeyPrevProps: null,
  updateMsg: null,
  checking: false,
  progress: null,
};
const settingsBusyListeners = new Set<() => void>();
const subscribeSettingsBusy = (listener: () => void): (() => void) => {
  settingsBusyListeners.add(listener);
  return () => { settingsBusyListeners.delete(listener); };
};
const getSettingsBusySnapshot = (): SettingsBusyState => settingsBusyState;
const setSettingsBusy = (patch: Partial<SettingsBusyState>): void => {
  settingsBusyState = { ...settingsBusyState, ...patch };
  settingsBusyListeners.forEach((listener) => listener());
};
const updateBackupSummary = (updater: (summary: BackupImportSummary | null) => BackupImportSummary | null): void =>
  setSettingsBusy({ backupSummary: updater(settingsBusyState.backupSummary) });
const useSettingsBusy = (): SettingsBusyState =>
  useSyncExternalStore(subscribeSettingsBusy, getSettingsBusySnapshot, getSettingsBusySnapshot);
const bumpSavingCount = (delta: number): void =>
  setSettingsBusy({ savingCount: Math.max(0, settingsBusyState.savingCount + delta) });

/** Two accelerator fields saved together. */
const GlobalShortcuts: React.FC<{ nextHotkey: string; pauseHotkey: string; disabled?: boolean; onSavingChange?: (delta: number) => void; onSave?: (partial: Partial<AppSettings>) => Promise<void> }> = ({ nextHotkey, pauseHotkey, disabled = false, onSavingChange, onSave }) => {
  const updateSettings = useAppStore((s) => s.updateSettings);
  // Draft, saving flag and status live in the module registry: leaving the
  // Settings tab mid-edit or mid-save must not lose the typed values or the
  // in-flight/failure state (a null draft simply follows the saved props).
  const registry = useSettingsBusy();
  const next = registry.hotkeyDraft?.next ?? nextHotkey;
  const pause = registry.hotkeyDraft?.pause ?? pauseHotkey;
  const status = registry.hotkeyStatus;
  const saving = registry.hotkeySaving;
  const dirty = rustTrim(next) !== rustTrim(nextHotkey) || rustTrim(pause) !== rustTrim(pauseHotkey);
  const draftNextRef = useRef(next);
  draftNextRef.current = next;
  const draftPauseRef = useRef(pause);
  draftPauseRef.current = pause;
  useEffect(() => {
    // Prev props live in the module registry, not a per-instance ref: a
    // remount re-initializing the ref from current props would call an
    // external replacement that landed while unmounted "no change" and
    // keep the stale draft over the new saved values.
    const prev = settingsBusyState.hotkeyPrevProps ?? { nextHotkey, pauseHotkey };
    const external = prev.nextHotkey !== nextHotkey || prev.pauseHotkey !== pauseHotkey;
    if (!external) {
      if (!settingsBusyState.hotkeyPrevProps) setSettingsBusy({ hotkeyPrevProps: { nextHotkey, pauseHotkey } });
      return; // a null draft follows the props; a typed draft is preserved
    }
    const reconciled = { nextHotkey, pauseHotkey };
    // Our own writes echoed back through the props, and a failed save's
    // revert to the pre-edit values, are not external replacements (the
    // protection record lives in the registry with the draft, so this
    // survives a remount mid-save too).
    const protection = settingsBusyState.hotkeyProtection;
    if (protection && protection.nextHotkey === nextHotkey && protection.pauseHotkey === pauseHotkey) {
      if (protection.kind === 'self'
        && rustTrim(draftNextRef.current) === rustTrim(nextHotkey) && rustTrim(draftPauseRef.current) === rustTrim(pauseHotkey)) {
        // Echo of our own save, draft still what we saved: settle to props —
        // unless the save is still in flight, in which case keep the draft
        // until success is confirmed (a later failure must still have the
        // attempted values; the save's own success path nulls the draft).
        if (settingsBusyState.hotkeySaving) {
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
    if (saving || disabled) return;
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
        hotkeyStatus: { error: true, text: errorMessage(err) },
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
          <input type="text" className="button" placeholder={`CmdOrCtrl+Alt+${HOTKEY_SHIFT}Right`} value={next} disabled={saving || disabled} onChange={(e) => setSettingsBusy({ hotkeyDraft: { next: e.target.value, pause }, hotkeyStatus: null })} />
        </label>
        <label className="settings-field">
          <span>Pause / resume</span>
          <input type="text" className="button" placeholder={`CmdOrCtrl+Alt+${HOTKEY_SHIFT}P`} value={pause} disabled={saving || disabled} onChange={(e) => setSettingsBusy({ hotkeyDraft: { next, pause: e.target.value }, hotkeyStatus: null })} />
        </label>
        <div className="view-subtitle" style={{ marginBottom: 10 }}>
          For example CmdOrCtrl+Alt+{HOTKEY_SHIFT}Right. Leave empty to turn off.
        </div>
        <div style={{ display: 'flex', gap: 10, alignItems: 'center' }}>
          <button type="submit" className="button" disabled={!dirty || saving || disabled}>{saving ? 'Saving…' : 'Save shortcuts'}</button>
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
      invoke<GpuAdapterInfo[]>('gpu_list_adapters')
        .then((list) => {
          if (cancelled || token !== loadTokenRef.current) return;
          // An empty-but-successful list has not landed: the adapter
          // enumeration may not be ready yet, and judging a saved adapter
          // against [] would claim "(not found)" for a GPU that exists.
          // Keep retrying with bounded backoff until non-empty or the
          // value changes (effect cleanup cancels).
          if (!Array.isArray(list) || list.length === 0) { scheduleRetry(attempt); return; }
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
  const recommended = list.find((a) => a.recommended) ?? list.find((a) => a.kind === 'integrated') ?? list[0];
  const keyOf = (a: GpuAdapterInfo): string => (a === recommended ? 'auto' : `adapter:${a.name}`);
  // Don't offer adapters the backend would reject as a setting: a name over
  // 200 characters (`is_valid_setting`) or whitespace-only (Rust trim).
  const offerable = list.filter((a) => rustTrim(a.name) !== '' && [...a.name].length <= 200);
  const options: Array<readonly [string, string]> = offerable.length === 0
    ? [['auto', 'Automatic (recommended)']]
    : offerable.map((a) => [keyOf(a), `${a.name} (${GPU_KIND_LABEL[a.kind]}${a === recommended && offerable.length > 1 ? ', recommended' : ''})`] as const);
  // 'auto' is always offered: when the recommended adapter itself is not
  // offerable (invalid name), no mapped option carries the 'auto' key.
  if (!options.some(([key]) => key === 'auto')) options.unshift(['auto', 'Automatic (recommended)']);
  // Show a saved name or kind as the GPU it lands on. Matching mirrors the
  // backend: Rust-trim both sides, ASCII-fold only (no Unicode lowercase),
  // and over the OFFERABLE list only — a GPU the backend would reject as a
  // setting must not be matched (and offered) as the saved value.
  const trimmedValue = rustTrim(value);
  const named = trimmedValue.startsWith('adapter:')
    ? offerable.find((a) => asciiFold(rustTrim(a.name)) === asciiFold(rustTrim(trimmedValue.slice('adapter:'.length))))
    : undefined;
  // Mirror the backend's kind_order (gpu_select.rs): the other named kind
  // next, then 'other' — with only other-kind adapters the legacy value
  // lands on the FIRST other adapter, not on 'auto'/the recommended one.
  const ofKind = value === 'integrated' || value === 'dedicated'
    ? offerable.find((a) => a.kind === value) ?? offerable.find((a) => a.kind !== 'other') ?? offerable[0]
    : undefined;
  const landed = named ?? ofKind;
  const selected = landed ? keyOf(landed)
    : value === 'auto' ? 'auto'
    // Legacy integrated/dedicated are retained while the list is still
    // loading (or failed to load): collapsing them to 'auto' would claim a
    // choice the user never saved; the not-found push below labels them
    // with the loading/failure note instead.
    : value === 'integrated' || value === 'dedicated'
      ? (adapters === null || loadFailed ? value : 'auto')
      : value;
  // A saved adapter missing from the list is only "(not found)" once a load has
  // actually succeeded: while loading show a placeholder, and on failure retain
  // the saved name with an error note instead of claiming it does not exist.
  if (!options.some(([key]) => key === selected)) {
    const suffix = loadFailed ? " (couldn't load list)" : adapters === null ? ' (loading…)' : ' (not found)';
    options.push([selected, selected.replace(/^adapter:/, '') + suffix]);
  }
  const inUse = list.find((a) => a.inUse);
  return (
    <>
      <div style={{ fontSize: 13, margin: '14px 0 2px' }}>Graphics card</div>
      <div className="view-subtitle" style={{ marginTop: 0, marginBottom: 8 }}>
        The recommended GPU drives your displays.
        {list.length === 1 && ' This computer has one GPU.'}
      </div>
      <Dropdown<string> label="Graphics card" value={selected} options={options} disabled={disabled} onChange={(next) => { if (next !== selected) onChange(next); }} />
      {inUse && <div className="view-subtitle" role="status" style={{ marginTop: 6 }}>In use: {inUse.name}</div>}
    </>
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
  const setSummary = (next: BackupImportSummary | null) => setSettingsBusy({ backupSummary: next });

  const doExport = async () => {
    if (downloadingMissing || disabled || playlistsBusyAny || isAnyPlaylistsBusy()) return;
    setBusyAction('export');
    // Hold the shared playlists-busy registry for the whole export (dialog +
    // write), like a restore: a playlist save/import/delete started mid-export
    // would make the captured file inconsistent with the library it claims.
    setPlaylistsBusy({ importingPlaylists: true });
    try {
      const path = await saveDialog({ defaultPath: 'truongpaper-backup.json', filters: BACKUP_FILTER, title: 'Save backup' });
      if (!path) return;
      await exportBackup(path);
      toast.success('Backup saved');
    } catch (err) { toast.error(err, 'Could not save the backup'); }
    finally { setPlaylistsBusy({ importingPlaylists: false }); setBusyAction(null); }
  };
  const doImport = async () => {
    // A backup restore replaces playlists wholesale: refuse while a
    // playlist save/import/delete is in flight, and hold the shared
    // playlists-busy registry for the whole restore (dialog + confirm +
    // import) so none can start mid-restore and race it.
    if (downloadingMissing || disabled || playlistsBusyAny || isAnyPlaylistsBusy()) return;
    setBusyAction('import');
    setPlaylistsBusy({ importingPlaylists: true });
    try {
      const picked = await openDialog({ multiple: false, directory: false, filters: BACKUP_FILTER, title: 'Restore from backup' });
      const path = Array.isArray(picked) ? picked[0] : picked;
      if (!path) return;
      if (!await confirmAction('Restore from this backup?', 'Restore', 'Your current settings and playlists are replaced by the ones in the file.')) return;
      const restored = await importBackup(path);
      setSummary(restored);
      const skipped: string[] = [];
      if (!restored.settings) skipped.push('settings were not restored');
      if ((restored as BackupImportSummary & { hotkeysSkipped?: boolean }).hotkeysSkipped) skipped.push('keyboard shortcuts were skipped');
      if (restored.refreshFailures?.length > 0) {
        skipped.push(`${plural(restored.refreshFailures.length, 'display')} could not be refreshed (${restored.refreshFailures.join(', ')})`);
      }
      if (skipped.length > 0) toast.error(new Error(`Backup restored, but ${skipped.join(' and ')}.`), 'Partial restore');
      else toast.success('Backup restored');
    } catch (err) { toast.error(err, 'Could not restore the backup'); }
    finally { setPlaylistsBusy({ importingPlaylists: false }); setBusyAction(null); }
  };
  const downloadMissing = async () => {
    if (!summary || downloadingMissing || busy || disabled) return;
    // Each download resolves only when it is finished, so say so up front.
    setDownloadingMissing(true);
    toast.info(`Downloading ${plural(summary.missingWorkshopIds.length, 'wallpaper')}. Progress shows in Library.`);
    let done = 0;
    let failure: unknown = null;
    const downloaded = new Set<string>();
    try {
      // Start them all together: each resolves only when its download finishes, and
      // progress for every one shows in Library meanwhile.
      await Promise.all(summary.missingWorkshopIds.map(async (id) => {
        try { await downloadWorkshopItem(id); done += 1; downloaded.add(id); }
        catch (err) { if (!isCancelMessage(err)) failure = err; }
      }));
    } finally {
      setDownloadingMissing(false);
      if (downloaded.size > 0) {
        updateBackupSummary((prev) => (prev ? { ...prev, missingWorkshopIds: prev.missingWorkshopIds.filter((id) => !downloaded.has(id)) } : prev));
      }
    }
    if (done) toast.success(`Downloaded ${plural(done, 'wallpaper')}`);
    if (failure) toast.error(failure, 'Some wallpapers could not be downloaded');
  };

  return (
    <>
      <SectionTitle>Backup & restore</SectionTitle>
      <div className="card" style={{ padding: 16 }}>
        <div className="view-subtitle" style={{ marginTop: 0, marginBottom: 12 }}>
          Settings, playlists and favorites in one file. Wallpaper files are not included.
        </div>
        <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
          <button type="button" className="button" disabled={busy || downloadingMissing || disabled || playlistsBusyAny} aria-busy={busyAction === 'export'} onClick={() => void doExport()}><Download size={14} /> {busyAction === 'export' ? 'Saving backup…' : 'Save backup…'}</button>
          <button type="button" className="button" disabled={busy || downloadingMissing || disabled || playlistsBusyAny} aria-busy={busyAction === 'import'} onClick={() => void doImport()}><Upload size={14} /> {busyAction === 'import' ? 'Restoring…' : 'Restore from backup…'}</button>
        </div>
        {summary && (
          <div className="backup-summary" role="status">
            <div>Restored {summary.settings ? 'settings, ' : ''}{plural(summary.playlists, 'playlist')}, {plural(summary.favorites, 'favorite')} and {plural(summary.wallpapers, 'wallpaper')}.</div>
            {!summary.settings && <div>Settings were not restored from this backup.</div>}
            {(summary as BackupImportSummary & { hotkeysSkipped?: boolean }).hotkeysSkipped && <div>Keyboard shortcuts could not be registered and were skipped.</div>}
            {summary.refreshFailures?.length > 0 && <div>{plural(summary.refreshFailures.length, 'display')} could not be refreshed ({summary.refreshFailures.join(', ')}) and {summary.refreshFailures.length === 1 ? 'keeps' : 'keep'} showing the previous wallpaper.</div>}
            {summary.missingWorkshopIds.length > 0 && (
              <div className="backup-missing">
                <span>{plural(summary.missingWorkshopIds.length, 'Workshop wallpaper')} {summary.missingWorkshopIds.length === 1 ? 'is' : 'are'} not on this computer.</span>
                <button type="button" className="button button-primary" disabled={downloadingMissing || busy || disabled} onClick={() => void downloadMissing()}>
                  {downloadingMissing ? 'Downloading…' : `Download missing (${summary.missingWorkshopIds.length})`}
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
    if (settingsBusyState.backupAction === 'import') {
      toast.error(new Error('A backup is being restored — wait for it to finish before changing settings'), 'Could not save');
      return Promise.resolve();
    }
    bumpSavingCount(1);
    return store(partial)
      .then(() => toast.success('Saved'), (err) => toast.error(err, 'Could not save'))
      .finally(() => bumpSavingCount(-1));
  };
  /** Restore gate for the hotkey form's own save path (which does its own
   *  status/toast, so it cannot reuse the toasting wrapper above): reject
   *  while a backup restore is replacing settings wholesale. */
  const saveHotkeysGated = (partial: Partial<AppSettings>): Promise<void> => {
    if (settingsBusyState.backupAction === 'import') {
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
  const updateCheckSeqRef = useRef(0);
  const runCheck = async () => {
    const seq = ++updateCheckSeqRef.current;
    setSettingsBusy({ checking: true, updateMsg: null });
    try {
      const found = await checkForUpdate();
      if (seq !== updateCheckSeqRef.current) return;
      setSettingsBusy({ updateMsg: found ? `TruongPaper ${found.version} is available` : 'You are on the latest version' });
    } catch (err) {
      if (seq !== updateCheckSeqRef.current) return;
      setSettingsBusy({ updateMsg: err instanceof Error ? err.message : String(err) });
    } finally {
      if (seq === updateCheckSeqRef.current) setSettingsBusy({ checking: false });
    }
  };

  const runInstall = async () => {
    updateCheckSeqRef.current += 1;
    setInstalling(true);
    setSettingsBusy({ checking: false, updateMsg: 'Downloading update…' });
    try {
      await installUpdate((downloaded, total) => setSettingsBusy({ progress: { downloaded, total } }));
    } catch (err) {
      setSettingsBusy({ updateMsg: err instanceof Error ? err.message : String(err), progress: null });
    } finally {
      setInstalling(false);
    }
  };

  if (!settings) {
    return (
      <div className="settings-view">
        <ViewHeader title="Settings" />
        <div style={{ fontSize: 13, color: 'var(--text-muted)' }}>Loading settings…</div>
      </div>
    );
  }

  return (
    <div className="settings-view">
      <ViewHeader title="Settings" subtitle={version ? `TruongPaper v${version}` : undefined} />

      <SectionTitle>Performance</SectionTitle>
      <div className="card" style={{ padding: 16 }}>
        <div style={{ fontSize: 13, marginBottom: 2 }}>Animation smoothness</div>
        <div className="view-subtitle" style={{ marginTop: 0, marginBottom: 8 }}>Higher uses more power.</div>
        <SegmentedControl
          label="Animation smoothness"
          value={String(settings.fpsCap)}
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
        <button type="button" className="button" disabled={backupBusy || installing} onClick={openSteamAuthModal}>
          <LogIn size={14} /> {steamAccount ? 'Switch account' : 'Sign in to Steam'}
        </button>
        {steamAccount && (
          <button type="button" className="button" disabled={backupBusy || installing} onClick={async () => {
            if (!await confirmAction('Sign out of Steam?', 'Sign out', 'You will need to sign in again to download Workshop wallpapers.')) return;
            try { await steamLogout(); toast.success('Signed out of Steam'); } catch (err) { toast.error(err); }
          }}>
            <LogOut size={14} /> Sign out
          </button>
        )}
      </div>

      <SectionTitle>Updates</SectionTitle>
      <div className="card" style={{ padding: 16 }}>
        <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}>
          <button type="button" className="button" disabled={checking || backupBusy || installing} onClick={() => void runCheck()}>
            <RefreshCw size={14} /> {checking ? 'Checking…' : 'Check for Updates'}
          </button>
          {update && (
            <button type="button" className="button button-primary" disabled={checking || !!progress || backupBusy || installing} onClick={() => void runInstall()}>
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
            {progress.total
              ? `${Math.round((progress.downloaded / progress.total) * 100)}% downloaded`
              : `${Math.round(progress.downloaded / 1024)} KB downloaded`}
          </div>
        )}
      </div>
    </div>
  );
};
