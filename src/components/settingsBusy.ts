// src/components/settingsBusy.ts
// Busy flags (and the last backup summary) that survive the Settings view
// unmounting on a tab switch (module state): an export/import/download/install
// started there keeps its busy mark when the user leaves and comes back,
// instead of the controls re-enabling mid-flight. Held as an external store
// (immutable snapshots swapped on every write, subscribers notified) so a
// remounted view reflects changes that landed while it was gone — e.g. a busy
// flag cleared by the still-running async work — instead of only ever reading
// the registry once on mount. Kept in its own module so other hosts that
// write settings (Photos, the details drawer) can consult the same registry
// — in particular the backup-restore gate — without importing the Settings
// view module.
import { useSyncExternalStore } from 'react';
import type { BackupImportSummary } from '../types/ipc';

export interface SettingsBusyState {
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
export const subscribeSettingsBusy = (listener: () => void): (() => void) => {
  settingsBusyListeners.add(listener);
  return () => { settingsBusyListeners.delete(listener); };
};
export const getSettingsBusySnapshot = (): SettingsBusyState => settingsBusyState;
/** Synchronous read of the current registry snapshot. */
export const getSettingsBusyState = (): SettingsBusyState => settingsBusyState;
/** True while a backup restore is replacing settings wholesale: no other
 *  settings write may race it (a write landing mid-restore would report
 *  success and then be overwritten by the restore). */
export const isBackupImporting = (): boolean => settingsBusyState.backupAction === 'import';
export const setSettingsBusy = (patch: Partial<SettingsBusyState>): void => {
  settingsBusyState = { ...settingsBusyState, ...patch };
  // Per-listener guard: one throwing subscriber must not break the others
  // (or escape into the write that triggered the notification).
  settingsBusyListeners.forEach((listener) => { try { listener(); } catch { /* guarded */ } });
};
export const updateBackupSummary = (updater: (summary: BackupImportSummary | null) => BackupImportSummary | null): void =>
  setSettingsBusy({ backupSummary: updater(settingsBusyState.backupSummary) });
export const useSettingsBusy = (): SettingsBusyState =>
  useSyncExternalStore(subscribeSettingsBusy, getSettingsBusySnapshot, getSettingsBusySnapshot);
export const bumpSavingCount = (delta: number): void =>
  setSettingsBusy({ savingCount: Math.max(0, settingsBusyState.savingCount + delta) });
