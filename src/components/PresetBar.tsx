import { Dropdown } from './Dropdown';
// src/components/PresetBar.tsx
// "[Choose a preset v]" selector above the Live Inspector, backed by
// `wallpaper_save_preset` / `wallpaper_apply_preset`.
import React, { useEffect, useMemo, useRef, useState } from 'react';
import { Save } from 'lucide-react';
import { errorMessage, useAppStore } from '../store/useAppStore';
import { CancelledError, toast } from '../store/feedback';
import { capTrimmedLength, rustTrim } from '../lib/format';
import { getPlaylistsBusyState, isAnyPlaylistsBusy, setPlaylistsBusy, usePlaylistsBusy } from './playlistsBusy';

/** Save/apply REGISTER in the shared playlists-busy registry (not only
 *  consult it), so a playlist save/import/delete started from the view
 *  waits for a preset write in flight here instead of racing it. Claims are
 *  module-level (like the registry) so they stay correct across a drawer
 *  remount mid-flight, and only the last release clears the flag. Each bar
 *  INSTANCE claims under a unique mount token: "busy by others" checks THIS
 *  token (a second bar's own claim must disable this bar, not pose as its
 *  own claim), so own-claim checks are per-token, never a shared counter. */
/** Stable empty-list fallback for the presets selector: a fresh []
 *  per snapshot would defeat useSyncExternalStore's cache and loop. */
const EMPTY_PRESET_LIST: never[] = [];

let presetBusyClaimSeq = 0;
const presetBusyClaimsByToken = new Map<string, number>();
const presetBusyClaimCount = (): number => {
  let total = 0;
  for (const count of presetBusyClaimsByToken.values()) total += count;
  return total;
};
const claimPresetBusy = (token: string): void => {
  presetBusyClaimsByToken.set(token, (presetBusyClaimsByToken.get(token) ?? 0) + 1);
  setPlaylistsBusy({ savingDraft: true });
};
const releasePresetBusy = (token: string): void => {
  const current = presetBusyClaimsByToken.get(token) ?? 0;
  if (current <= 1) presetBusyClaimsByToken.delete(token);
  else presetBusyClaimsByToken.set(token, current - 1);
  if (presetBusyClaimCount() === 0) setPlaylistsBusy({ savingDraft: false });
};

/** Live-preset id (round-50): a preset counts as LIVE for selection /
 *  applied-target purposes only when its id is usable (non-blank after
 *  Rust trim) AND its name is non-blank — a preset whose name was
 *  blanked wholesale (backup restore) is as dead as a deleted one, so
 *  keeping it selected/applied would roll every later failure back to
 *  a phantom. presetId/name are read ONCE each here. */
const livePresetIdOf = (p: unknown): string | null => {
  try {
    if (!p || typeof p !== 'object') return null;
    const pid: unknown = (p as { presetId?: unknown }).presetId;
    if (typeof pid !== 'string' || rustTrim(pid) === '') return null;
    const pname: unknown = (p as { name?: unknown }).name;
    if (typeof pname !== 'string' || rustTrim(pname) === '') return null;
    return pid;
  } catch { return null; }
};

export const PresetBar: React.FC<{ wallpaperId: string }> = ({ wallpaperId }) => {
  // Unique mount token for this instance's busy claims (see registry above).
  const [busyToken] = useState(() => `preset-bar-${++presetBusyClaimSeq}`);
  const ownPresetClaims = (): number => presetBusyClaimsByToken.get(busyToken) ?? 0;
  // Busy by OTHERS for the post-claim rechecks: after claimPresetBusy the
  // "own === 0" shape is dead (our own claim makes the count never 0), so
  // the recheck must count claims by OTHER tokens plus the import/delete
  // registry flags (never set by preset claims). `savingDraft` alone
  // cannot count here — our own claim holds it.
  const busyByOthers = (): boolean => {
    if (presetBusyClaimCount() - ownPresetClaims() > 0) return true;
    const state = getPlaylistsBusyState();
    return state.importingPlaylists || state.deletingPlaylist;
  };
  // Guarded selector: a null/non-object/throwing presetsByWallpaper (or
  // a non-array entry) degrades to [] instead of throwing out of render.
  const presets = useAppStore((s) => {
    try {
      const map: unknown = s.presetsByWallpaper;
      if (!map || typeof map !== 'object') return EMPTY_PRESET_LIST;
      const list: unknown = (map as Record<string, unknown>)[wallpaperId];
      return Array.isArray(list) ? list : EMPTY_PRESET_LIST;
    } catch { return EMPTY_PRESET_LIST; }
  });
  const savePreset = useAppStore((s) => s.savePreset);
  const applyPreset = useAppStore((s) => s.applyPreset);
  const [name, setNameState] = useState('');
  const [selected, setSelectedState] = useState('');
  // Bumped to remount the Dropdown when a rollback target equals the
  // failing preset (see rollbackSelection): a controlled value that never
  // changes leaves the Dropdown suppressing a re-pick of the same preset.
  const [dropdownNonce, setDropdownNonce] = useState(0);
  const [msg, setMsg] = useState<string | null>(null);
  const [msgError, setMsgError] = useState(false);
  const [saving, setSaving] = useState(false);
  const savingRef = useRef(false);
  const nameRef = useRef('');
  const selectedRef = useRef('');
  const applySeq = useRef(0);
  // The last preset that actually applied (not merely the last one selected):
  // in an A→B→C queue B may be seq-skipped, so C's failure must roll back to A.
  const appliedIdRef = useRef('');
  // Set at rollback (see rollbackSelection) when the nonce remount must
  // explicitly refocus the remounted Dropdown trigger.
  const presetRollbackRefocusRef = useRef(false);
  // Whether the Dropdown trigger (inside presetWrapRef) was the focused
  // control — mirrors focusedControlRef==='preset' for the rollback path
  // (declared here so rollbackSelection can read it).
  const presetTriggerFocusedRef = useRef(false);
  // A pick queued behind an in-flight apply (chosen via the portaled menu
  // while this bar was disabled) is also a preset origin for the rollback
  // refocus, even if focus was explicitly moved elsewhere afterwards.
  const presetQueuedPickRef = useRef(false);
  // Seq of the apply whose queued pick set the flag above: the flag must
  // be cleared when THAT apply settles (success / seq-skip / silent
  // failure alike), and only then — an older settle must not clear a
  // newer queued pick's origin, and a stale flag left set on success
  // made a later unrelated rollback refocus the preset trigger.
  const presetQueuedPickSeqRef = useRef(-1);
  const clearQueuedPickFor = (seq: number) => {
    if (presetQueuedPickSeqRef.current === seq) {
      presetQueuedPickSeqRef.current = -1;
      presetQueuedPickRef.current = false;
    }
  };
  const [applyPending, setApplyPending] = useState(0);
  const setName = (value: string) => { nameRef.current = value; setNameState(value); };
  const setSelected = (value: string) => { selectedRef.current = value; setSelectedState(value); };
  // Roll the selection back to the last applied preset after a failed /
  // bailed apply. When that target IS the failing preset, restoring it
  // would leave the failed preset selected with an unchanged Dropdown
  // value — and the Dropdown suppresses same-value changes, so the user
  // could never re-pick it to retry. Clear to the "Choose a preset"
  // placeholder and remount the Dropdown (nonce key) instead, so the
  // same preset can be picked again.
  const rollbackSelection = (failingId: string) => {
    const target = appliedIdRef.current;
    if (target === failingId) {
      // The nonce remount unmounts the (possibly focused) trigger, dropping
      // focus to <body> — and the generic settle refocus below may then
      // refuse to reclaim it (away tracking, e.g. a queued pick chosen via
      // the portaled menu OUTSIDE this bar while an earlier apply was in
      // flight counts as "away"). Record the preset-origin reclaim NOW,
      // while the focused/queued-origin state is still readable: the
      // trigger (or a queued dropdown pick, whose choose() refocused it)
      // held focus. The nonce effect below then refocuses the REMOUNTED
      // trigger explicitly instead of stranding focus on <body>.
      const activeNow = typeof document !== 'undefined' ? document.activeElement : null;
      const triggerFocused = presetTriggerFocusedRef.current || presetQueuedPickRef.current
        || !!(activeNow instanceof Node && (activeNow as HTMLElement).closest?.('.dropdown-trigger'));
      if (triggerFocused) presetRollbackRefocusRef.current = true;
      presetQueuedPickRef.current = false;
      presetQueuedPickSeqRef.current = -1;
      setSelected('');
      setDropdownNonce((n) => n + 1);
    } else {
      presetQueuedPickRef.current = false;
      presetQueuedPickSeqRef.current = -1;
      setSelected(target);
    }
  };
  // Reconcile the selection (and the applied rollback target) against the
  // CURRENT preset list: a wholesale replacement (e.g. a backup restore
  // into an inert drawer) can delete the selected/applied id, and keeping
  // it leaves a phantom Dropdown value whose apply always fails and rolls
  // back to the same dead id.
  // ONE shared plain snapshot for reconcile + options (round-54):
  // presetId/name are read ONCE per entry here (index loop with a
  // per-index try — a throwing index read drops only that index,
  // which for-of would escape), and both consumers below derive from
  // these plain copies, so a per-read-varying getter can no longer
  // pair the reconcile's live-id ruling with a different options
  // ruling in the same render.
  const presetSnapshot = useMemo<Array<{ presetId: unknown; name: unknown }>>(() => {
    const entries: Array<{ presetId: unknown; name: unknown }> = [];
    try {
      if (Array.isArray(presets)) {
        let rawLength = 0;
        try { rawLength = presets.length; } catch { return entries; }
        const count = typeof rawLength === 'number' && Number.isFinite(rawLength) && rawLength > 0 ? Math.floor(rawLength) : 0;
        for (let presetIndex = 0; presetIndex < count; presetIndex += 1) {
          let entry: unknown;
          try { entry = presets[presetIndex]; } catch { continue; }
          let pid: unknown;
          try { pid = (entry as { presetId?: unknown } | null)?.presetId; } catch { pid = undefined; }
          let pname: unknown;
          try { pname = (entry as { name?: unknown } | null)?.name; } catch { pname = undefined; }
          entries.push({ presetId: pid, name: pname });
        }
      }
    } catch { /* unreadable list: keep the accumulated prefix */ }
    return entries;
  }, [presets]);
  const prevPresetIdsRef = useRef<string | null>(null);
  useEffect(() => {
    // Guarded reconcile over the shared snapshot: only string ids can
    // match the selection. LIVE = usable id AND non-blank name
    // (round-50): a preset whose name was blanked no longer counts,
    // and the signature carries each entry's name VALIDITY so a name
    // blanking/restoring (same ids, validity flip) still re-runs the
    // reconcile instead of early-returning on an unchanged signature.
    const ids: string[] = [];
    const sigParts: string[] = [];
    for (const e of presetSnapshot) {
      const pid: unknown = e.presetId;
      const pname: unknown = e.name;
      const usableId = typeof pid === 'string' && rustTrim(pid) !== '';
      const nameValid = typeof pname === 'string' && rustTrim(pname) !== '';
      sigParts.push(`${typeof pid === 'string' ? pid : '<non-string>'}\u0001${usableId ? 1 : 0}\u0001${nameValid ? 1 : 0}`);
      if (usableId && nameValid) ids.push(pid as string);
    }
    // Unambiguous signature (round-54): JSON encoding escapes any
    // separator bytes inside an id, so two different id lists can
    // never collide onto one joined signature (the old \u0000 join
    // let an id containing \u0000 shift entry boundaries).
    const sig = JSON.stringify(sigParts);
    if (prevPresetIdsRef.current === sig) return;
    prevPresetIdsRef.current = sig;
    const idSet = new Set(ids);
    if (selectedRef.current && !idSet.has(selectedRef.current)) setSelected('');
    if (appliedIdRef.current && !idSet.has(appliedIdRef.current)) appliedIdRef.current = '';
  }, [presetSnapshot]);
  // Applies are serialized through this chain (see onApply below).
  const applyChainRef = useRef<Promise<unknown>>(Promise.resolve());
  // Focus recovery: saving/applying disables the name input + save button,
  // dropping a focused one's focus to <body>. Remember which held focus and
  // hand it back on settle (falling back to the other when the first stays
  // disabled, e.g. the name cleared after a successful save).
  const nameInputRef = useRef<HTMLInputElement>(null);
  const saveBtnRef = useRef<HTMLButtonElement>(null);
  const focusedControlRef = useRef<'name' | 'save' | 'preset' | null>(null);
  const presetWrapRef = useRef<HTMLDivElement>(null);
  // A playlist import restore holds the shared busy registry while it writes
  // presets between the imported rewrite and its snapshot: a drawer save/
  // apply started meanwhile would land between them, so consult the registry.
  const playlistsBusy = usePlaylistsBusy();
  // Busy by OTHERS: our own preset claims hold the registry flag too, and
  // must not disable this bar's own dropdown (queued applies are chosen
  // while an earlier apply is still in flight).
  const sharedBusy = ownPresetClaims() === 0
    && (playlistsBusy.savingDraft || playlistsBusy.importingPlaylists || playlistsBusy.deletingPlaylist);
  const controlsDisabled = saving || applyPending > 0 || sharedBusy;
  const disablingRenderRef = useRef(false);
  disablingRenderRef.current = controlsDisabled;
  const wasControlsDisabledRef = useRef(false);
  const barRef = useRef<HTMLDivElement>(null);
  // Away tracking for the settle refocus: a pointer/wheel/keyboard-scroll
  // or focus move outside the bar during the disabled window cancels the
  // reclaim (focus sitting on <body> after a click on a non-focusable
  // element must not be stolen back at settle).
  const presetAwayRef = useRef(false);
  useEffect(() => {
    const outside = (event: Event) => {
      const target = event.target;
      return !(target instanceof Node && barRef.current?.contains(target));
    };
    const onAway = (event: Event) => {
      if (!disablingRenderRef.current) return;
      if (outside(event)) presetAwayRef.current = true;
    };
    const onKeyDown = (event: Event) => {
      if (!disablingRenderRef.current) return;
      const key = (event as KeyboardEvent).key;
      if (key !== 'ArrowLeft' && key !== 'ArrowRight' && key !== 'ArrowUp' && key !== 'ArrowDown'
        && key !== 'PageDown' && key !== 'PageUp' && key !== 'Home' && key !== 'End' && key !== ' ' && key !== 'Spacebar') return;
      if (outside(event)) presetAwayRef.current = true;
    };
    const onFocusIn = (event: Event) => {
      if (!disablingRenderRef.current) return;
      if (outside(event)) { focusedControlRef.current = null; presetTriggerFocusedRef.current = false; }
    };
    document.addEventListener('pointerdown', onAway, true);
    document.addEventListener('wheel', onAway, true);
    document.addEventListener('touchmove', onAway, true);
    document.addEventListener('scroll', onAway, true);
    document.addEventListener('keydown', onKeyDown, true);
    document.addEventListener('focusin', onFocusIn, true);
    return () => {
      document.removeEventListener('pointerdown', onAway, true);
      document.removeEventListener('wheel', onAway, true);
      document.removeEventListener('touchmove', onAway, true);
      document.removeEventListener('scroll', onAway, true);
      document.removeEventListener('keydown', onKeyDown, true);
      document.removeEventListener('focusin', onFocusIn, true);
    };
  }, []);
  useEffect(() => {
    const wasDisabled = wasControlsDisabledRef.current;
    wasControlsDisabledRef.current = controlsDisabled;
    // A new disabled cycle starts: a stale away record from before it must
    // not block this cycle's recovery.
    if (!wasDisabled && controlsDisabled) presetAwayRef.current = false;
    if (!wasDisabled || controlsDisabled) return;
    const wanted = focusedControlRef.current;
    focusedControlRef.current = null;
    if (presetAwayRef.current) { presetAwayRef.current = false; return; }
    if (!wanted || document.activeElement !== document.body) return;
    const primary = wanted === 'name' ? nameInputRef.current
      : wanted === 'preset' ? presetWrapRef.current?.querySelector<HTMLButtonElement>('.dropdown-trigger') ?? null
        : saveBtnRef.current;
    const fallback = wanted === 'name' ? saveBtnRef.current : nameInputRef.current;
    const isDisabledEl = (el: HTMLInputElement | HTMLButtonElement | null) =>
      !el || (el as HTMLButtonElement).disabled;
    (isDisabledEl(primary) ? fallback : primary)?.focus();
  }, [controlsDisabled]);
  // Rollback nonce-remount refocus: the remount (same commit as the settle
  // transition above, whose away check may have refused the reclaim) drops
  // focus to <body>. When the rollback was preset-origin (trigger focused /
  // a queued dropdown pick), explicitly focus the REMOUNTED trigger so
  // focus is not stranded on <body> — only from that stranded state, never
  // stealing focus the settle path (or the user) already placed.
  useEffect(() => {
    if (!presetRollbackRefocusRef.current) return;
    presetRollbackRefocusRef.current = false;
    if (typeof document === 'undefined' || document.activeElement !== document.body) return;
    const trigger = presetWrapRef.current?.querySelector<HTMLButtonElement>('.dropdown-trigger') ?? null;
    if (trigger && !trigger.disabled) {
      focusedControlRef.current = 'preset';
      presetTriggerFocusedRef.current = true;
      trigger.focus();
    }
  }, [dropdownNonce]);
  const controlBlur = (event: React.FocusEvent) => {
    if (disablingRenderRef.current) return;
    if (!(event.relatedTarget instanceof Node && nameInputRef.current?.parentElement?.contains(event.relatedTarget))) {
      focusedControlRef.current = null;
    }
  };

  const onSave = async (e: React.FormEvent) => {
    e.preventDefault();
    const submittedName = rustTrim(nameRef.current);
    // Busy by OTHERS only: our own preset claims holding the registry must
    // not block a further preset write queuing behind them in the chain.
    if (!submittedName || saving || savingRef.current || (ownPresetClaims() === 0 && isAnyPlaylistsBusy())) return;
    const selectedAtStart = selectedRef.current;
    savingRef.current = true;
    setSaving(true);
    // Register in the shared busy registry BEFORE the first await (the
    // guard above saw it free synchronously, so no external holder can
    // interleave): view saves/imports/deletes now wait this save out.
    claimPresetBusy(busyToken);
    try {
      // A save snapshots the live wallpaper: chain it behind any pending apply
      // so it captures the applied state, not a mid-apply race.
      await applyChainRef.current;
      // Busy by OTHERS only (excluding our own claim, which holds the
      // registry flag now): another bar's claim or an import/delete that
      // started while this save queued in the chain.
      if (busyByOthers()) { setMsg('Saving, importing or deleting is in progress — try again in a moment.'); setMsgError(true); return; }
      const preset = await savePreset(wallpaperId, submittedName);
      // Malformed-result guard (round-48): snapshot the typed name
      // BEFORE any clearing, and validate the returned preset before
      // trusting its id/name below — a null/partial/wrong-typed result
      // (mock or foreign savePreset) must keep the user's typed name
      // for a retry and surface an error here instead of clearing the
      // name and then throwing into the catch as a failed save.
      const nameSnapshotBeforeClear = nameRef.current;
      // Single guarded snapshot (round-49): presetId/name are read
      // ONCE each here and reused for every completion decision below
      // (live-list check, applied target, selection, message) — a
      // getter returning different values per read must not smuggle
      // a second id/name past the malformed guard.
      let savedPresetId = '';
      let savedPresetName = '';
      let malformedPreset = false;
      try {
        const rec = preset as unknown as { presetId?: unknown; name?: unknown } | null;
        const presetIdRaw: unknown = rec && typeof rec === 'object' && !Array.isArray(rec) ? rec.presetId : undefined;
        if (typeof presetIdRaw === 'string') savedPresetId = presetIdRaw;
        const presetNameRaw: unknown = rec && typeof rec === 'object' && !Array.isArray(rec) ? rec.name : undefined;
        if (typeof presetNameRaw === 'string') savedPresetName = presetNameRaw;
        malformedPreset = !rec || typeof rec !== 'object' || Array.isArray(rec)
          || typeof presetIdRaw !== 'string' || rustTrim(savedPresetId) === ''
          || typeof presetNameRaw !== 'string' || rustTrim(savedPresetName) === '';
      } catch { malformedPreset = true; }
      if (malformedPreset) {
        // Keep the typed name exactly as-is (the snapshot above is the
        // live ref value; nothing was cleared yet) and say so.
        void nameSnapshotBeforeClear;
        setMsg('The returned preset was invalid, so the save was not trusted. Your preset name was kept — try again.');
        setMsgError(true);
        return;
      }
      // Apply the completion only to fields the user has not touched during the flight.
      if (rustTrim(nameRef.current) === submittedName) setName('');
      // Applied-id live-list check (apply-path parity): record the saved
      // preset as the applied rollback target only when it is still in
      // the CURRENT live list at success — a wholesale replacement during
      // the flight (backup restore deleting it) must not leave a dead id
      // as the rollback target every later failure rolls back to.
      // The same live-list ruling gates the SELECTION below: selecting
      // a preset a wholesale replacement already deleted would leave a
      // phantom Dropdown value (the reconcile effect only runs on list
      // changes, so it would not clear a selection set after it ran).
      let savedPresetStillLive = false;
      try {
        const livePresets: unknown = useAppStore.getState().presetsByWallpaper?.[wallpaperId];
        // Live = usable id AND non-blank name (round-50, livePresetIdOf):
        // a wholesale replacement blanking the saved preset's name
        // during the flight must not leave it as the applied target.
        // Index loop with a per-index try (round-54): a throwing index
        // read drops only that index instead of escaping the whole
        // live check (forEach/.some iteration would throw past the
        // per-entry guard in livePresetIdOf).
        if (Array.isArray(livePresets)) {
          let liveLength = 0;
          try { liveLength = livePresets.length; } catch { liveLength = 0; }
          const liveCount = typeof liveLength === 'number' && Number.isFinite(liveLength) && liveLength > 0 ? Math.floor(liveLength) : 0;
          for (let liveIndex = 0; liveIndex < liveCount; liveIndex += 1) {
            let liveEntry: unknown;
            try { liveEntry = livePresets[liveIndex]; } catch { continue; }
            let liveId: string | null = null;
            try { liveId = livePresetIdOf(liveEntry); } catch { liveId = null; }
            if (liveId === savedPresetId) {
              appliedIdRef.current = savedPresetId;
              savedPresetStillLive = true;
              break;
            }
          }
        }
      } catch { /* unreadable list: leave the applied target unchanged */ }
      if (savedPresetStillLive && selectedRef.current === selectedAtStart) setSelected(savedPresetId);
      setMsg(`Saved "${savedPresetName}"`);
      setMsgError(false);
    } catch (err) {
      // A declined trust prompt (CancelledError) is not an alert —
      // suppress it like the apply path's toast suppression instead
      // of showing its bare "Cancelled" message inline.
      let cancelled = false;
      try { cancelled = err instanceof CancelledError; } catch { cancelled = false; }
      if (cancelled) {
        setMsg(null);
        setMsgError(false);
      } else {
        // Guarded fallback (round-51): errorMessage reads err.message /
        // String(err) unguarded — a throwing getter or toString must degrade
        // to a generic message here instead of escaping the catch as an
        // unhandled rejection with no error shown.
        let msgText: string;
        try { msgText = errorMessage(err); } catch { msgText = 'Could not save the preset.'; }
        setMsg(msgText);
        setMsgError(true);
      }
    } finally {
      releasePresetBusy(busyToken);
      savingRef.current = false;
      setSaving(false);
    }
  };

  // Applies are serialized through this chain: a new apply waits for the previous one
  // to settle instead of firing concurrently (the store drains its own queue, but the
  // component must not race its own selection/rollback bookkeeping either).
  const onApply = (presetId: string) => {
    // Busy by OTHERS only (see onSave): queued applies behind an in-flight
    // preset apply must still queue/seq-skip, not be refused outright.
    if (ownPresetClaims() === 0 && isAnyPlaylistsBusy()) return;
    setSelected(presetId);
    // Bump on every choice — including "Choose a preset" (clear) — so a late failure
    // from the previous apply cannot roll the selection back over the newer choice.
    const seq = ++applySeq.current;
    if (!presetId) return;
    // Queued behind an in-flight apply: remember the preset origin for a
    // possible rollback-remount refocus (see rollbackSelection).
    if (applyPending > 0) { presetQueuedPickRef.current = true; presetQueuedPickSeqRef.current = seq; }
    // Register synchronously at choice time (the guard above saw the
    // registry free): a view write started while this apply queues in the
    // chain must wait it out, not land between queue and execution.
    claimPresetBusy(busyToken);
    setApplyPending((n) => n + 1);
    const task = applyChainRef.current
      .then(async () => {
        if (seq !== applySeq.current) return;
        // A restore may have started while this apply queued behind another:
        // bail and roll the selection back so the same preset can be picked
        // again once the registry frees.
        // Busy by OTHERS only (excluding this apply's own claim, which
        // holds the flag): a mid-queue restore/other claim must bail here.
        if (busyByOthers()) {
          if (selectedRef.current === presetId) rollbackSelection(presetId);
          return;
        }
        await applyPreset(wallpaperId, presetId);
        // Record the applied rollback target only if the preset is still
        // in the CURRENT list at success: a wholesale replacement during
        // the flight (backup restore deleting it) must not leave a dead
        // id as the rollback target every later failure rolls back to.
        try {
          const livePresets: unknown = useAppStore.getState().presetsByWallpaper?.[wallpaperId];
          // Live = usable id AND non-blank name (round-50 parity with
          // the selection reconcile): a name-blanked replacement
          // during the flight is not an applied rollback target.
          // Index loop with a per-index try (round-54, save-complete
          // parity): a throwing index read drops only that index.
          if (Array.isArray(livePresets)) {
            let liveLength = 0;
            try { liveLength = livePresets.length; } catch { liveLength = 0; }
            const liveCount = typeof liveLength === 'number' && Number.isFinite(liveLength) && liveLength > 0 ? Math.floor(liveLength) : 0;
            for (let liveIndex = 0; liveIndex < liveCount; liveIndex += 1) {
              let liveEntry: unknown;
              try { liveEntry = livePresets[liveIndex]; } catch { continue; }
              let liveId: string | null = null;
              try { liveId = livePresetIdOf(liveEntry); } catch { liveId = null; }
              if (liveId === presetId) {
                appliedIdRef.current = presetId;
                break;
              }
            }
          }
        } catch { /* unreadable list: leave the applied target unchanged */ }
      })
      .catch((err) => {
        // Roll back only if this apply is still the current choice and the selection
        // hasn't changed since it started.
        if (seq !== applySeq.current || selectedRef.current !== presetId) return;
        // Roll back to the last preset that actually applied (not the previous
        // selection, which may have been seq-skipped in an A→B→C queue), so
        // picking the same preset again retries the apply (the Dropdown
        // suppresses same-value changes). When the rollback target is the
        // failing preset itself, rollbackSelection clears to the
        // placeholder (+ Dropdown remount) instead so a re-pick can fire.
        rollbackSelection(presetId);
        toast.error(err, 'Could not apply the preset');
      })
      // Every settle exit (success, seq-skip, busy bail, silent catch
      // return, rollback): clear this apply's queued-pick flag (seq-owned,
      // mirroring rollbackSelection's clear) so it cannot go stale and
      // pose as a preset origin for a later, unrelated rollback.
      .finally(() => { clearQueuedPickFor(seq); releasePresetBusy(busyToken); setApplyPending((n) => Math.max(0, n - 1)); });
    applyChainRef.current = task;
  };

  // Guarded dropdown options: entries with a non-string/empty presetId
  // or a non-string name (null entries, throwing getters, foreign
  // seeded rows) are skipped instead of throwing at render or posing
  // as unselectable options with a bogus value.
  const presetOptions: Array<readonly [string, string]> = useMemo(() => {
    const options: Array<readonly [string, string]> = [['', 'Choose a preset']];
    // Exact-presetId dedupe (round-53): duplicate rows for one preset
    // rendered two options with the SAME dropdown value — the later
    // one unreachable. First exact spelling wins.
    const seenPresetIds = new Set<string>();
    // Shared snapshot (round-54): options derive from the same plain
    // presetId/name copies the reconcile effect judged, never a
    // second read of the raw entries in this render.
    for (const e of presetSnapshot) {
      const pid: unknown = e.presetId;
      const pname: unknown = e.name;
      // Rust-trim-empty id/name skip (round-49): a whitespace-only
      // id/name poses as an unselectable/blank option today.
      if (typeof pid === 'string' && rustTrim(pid) !== '' && typeof pname === 'string' && rustTrim(pname) !== '') {
        if (seenPresetIds.has(pid)) continue;
        seenPresetIds.add(pid);
        options.push([pid, `Preset: ${pname}`] as const);
      }
    }
    return options;
  }, [presetSnapshot]);

  return (
    <div className="preset-bar" ref={barRef}>
      <div ref={presetWrapRef}
        onFocusCapture={(event) => {
          if ((event.target as HTMLElement).closest?.('.dropdown-trigger')) {
            focusedControlRef.current = 'preset';
            presetTriggerFocusedRef.current = true;
          }
        }}
        onBlurCapture={(event) => {
          if (disablingRenderRef.current) return;
          const next = event.relatedTarget as Node | null;
          if (!(next instanceof Node && presetWrapRef.current?.contains(next)) && focusedControlRef.current === 'preset') {
            focusedControlRef.current = null;
            presetTriggerFocusedRef.current = false;
          }
        }}>
        <Dropdown key={dropdownNonce} label="Preset" value={selected} disabled={saving || sharedBusy}
          options={presetOptions}
          onChange={onApply}
        />
      </div>
      <form onSubmit={onSave} className="preset-save">
        <input
          type="text"
          ref={nameInputRef}
          value={name}
          disabled={controlsDisabled}
          onFocus={() => { focusedControlRef.current = 'name'; presetTriggerFocusedRef.current = false; }}
          onBlur={controlBlur}
          // Raw typed text preserved (spaces included); trimming happens
          // only for validation/save, the cap applies to trimmed length.
          onChange={(e) => setName(capTrimmedLength(e.target.value, 128))}
          placeholder="Save current as preset…"
          aria-label="Preset name"
          className="button"
        />
        <button type="submit" ref={saveBtnRef} className="button" aria-label="Save preset" disabled={!rustTrim(name) || controlsDisabled}
          onFocus={() => { focusedControlRef.current = 'save'; presetTriggerFocusedRef.current = false; }}
          onBlur={controlBlur}>
          <Save size={12} />
        </button>
      </form>
      {msg && <div role={msgError ? 'alert' : 'status'} style={{ fontSize: 11, color: 'var(--text-muted)', marginTop: 6 }}>{msg}</div>}
    </div>
  );
};
