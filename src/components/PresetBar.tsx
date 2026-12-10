import { Dropdown } from './Dropdown';
// src/components/PresetBar.tsx
// "[Choose a preset v]" selector above the Live Inspector, backed by
// `wallpaper_save_preset` / `wallpaper_apply_preset`.
import React, { useEffect, useRef, useState } from 'react';
import { Save } from 'lucide-react';
import { errorMessage, useAppStore } from '../store/useAppStore';
import { toast } from '../store/feedback';
import { isAnyPlaylistsBusy, usePlaylistsBusy } from './playlistsBusy';

export const PresetBar: React.FC<{ wallpaperId: string }> = ({ wallpaperId }) => {
  const presets = useAppStore((s) => s.presetsByWallpaper[wallpaperId]) ?? [];
  const savePreset = useAppStore((s) => s.savePreset);
  const applyPreset = useAppStore((s) => s.applyPreset);
  const [name, setNameState] = useState('');
  const [selected, setSelectedState] = useState('');
  const [msg, setMsg] = useState<string | null>(null);
  const [msgError, setMsgError] = useState(false);
  const [saving, setSaving] = useState(false);
  const nameRef = useRef('');
  const selectedRef = useRef('');
  const applySeq = useRef(0);
  // The last preset that actually applied (not merely the last one selected):
  // in an A→B→C queue B may be seq-skipped, so C's failure must roll back to A.
  const appliedIdRef = useRef('');
  const [applyPending, setApplyPending] = useState(0);
  const setName = (value: string) => { nameRef.current = value; setNameState(value); };
  const setSelected = (value: string) => { selectedRef.current = value; setSelectedState(value); };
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
  const sharedBusy = playlistsBusy.savingDraft || playlistsBusy.importingPlaylists || playlistsBusy.deletingPlaylist;
  const controlsDisabled = saving || applyPending > 0 || sharedBusy;
  const disablingRenderRef = useRef(false);
  disablingRenderRef.current = controlsDisabled;
  const wasControlsDisabledRef = useRef(false);
  useEffect(() => {
    const wasDisabled = wasControlsDisabledRef.current;
    wasControlsDisabledRef.current = controlsDisabled;
    if (!wasDisabled || controlsDisabled) return;
    const wanted = focusedControlRef.current;
    focusedControlRef.current = null;
    if (!wanted || document.activeElement !== document.body) return;
    const primary = wanted === 'name' ? nameInputRef.current
      : wanted === 'preset' ? presetWrapRef.current?.querySelector<HTMLButtonElement>('.dropdown-trigger') ?? null
        : saveBtnRef.current;
    const fallback = wanted === 'name' ? saveBtnRef.current : nameInputRef.current;
    const isDisabledEl = (el: HTMLInputElement | HTMLButtonElement | null) =>
      !el || (el as HTMLButtonElement).disabled;
    (isDisabledEl(primary) ? fallback : primary)?.focus();
  }, [controlsDisabled]);
  const controlBlur = (event: React.FocusEvent) => {
    if (disablingRenderRef.current) return;
    if (!(event.relatedTarget instanceof Node && nameInputRef.current?.parentElement?.contains(event.relatedTarget))) {
      focusedControlRef.current = null;
    }
  };

  const onSave = async (e: React.FormEvent) => {
    e.preventDefault();
    const submittedName = nameRef.current.trim();
    if (!submittedName || saving || isAnyPlaylistsBusy()) return;
    const selectedAtStart = selectedRef.current;
    setSaving(true);
    try {
      // A save snapshots the live wallpaper: chain it behind any pending apply
      // so it captures the applied state, not a mid-apply race.
      await applyChainRef.current;
      if (isAnyPlaylistsBusy()) { setMsg('Saving, importing or deleting is in progress — try again in a moment.'); setMsgError(true); return; }
      const preset = await savePreset(wallpaperId, submittedName);
      // Apply the completion only to fields the user has not touched during the flight.
      if (nameRef.current.trim() === submittedName) setName('');
      appliedIdRef.current = preset.presetId;
      if (selectedRef.current === selectedAtStart) setSelected(preset.presetId);
      setMsg(`Saved "${preset.name}"`);
      setMsgError(false);
    } catch (err) {
      setMsg(errorMessage(err));
      setMsgError(true);
    } finally {
      setSaving(false);
    }
  };

  // Applies are serialized through this chain: a new apply waits for the previous one
  // to settle instead of firing concurrently (the store drains its own queue, but the
  // component must not race its own selection/rollback bookkeeping either).
  const onApply = (presetId: string) => {
    if (isAnyPlaylistsBusy()) return;
    setSelected(presetId);
    // Bump on every choice — including "Choose a preset" (clear) — so a late failure
    // from the previous apply cannot roll the selection back over the newer choice.
    const seq = ++applySeq.current;
    if (!presetId) return;
    setApplyPending((n) => n + 1);
    const task = applyChainRef.current
      .then(async () => {
        if (seq !== applySeq.current) return;
        // A restore may have started while this apply queued behind another:
        // bail and roll the selection back so the same preset can be picked
        // again once the registry frees.
        if (isAnyPlaylistsBusy()) {
          if (selectedRef.current === presetId) setSelected(appliedIdRef.current);
          return;
        }
        await applyPreset(wallpaperId, presetId);
        appliedIdRef.current = presetId;
      })
      .catch((err) => {
        // Roll back only if this apply is still the current choice and the selection
        // hasn't changed since it started.
        if (seq !== applySeq.current || selectedRef.current !== presetId) return;
        // Roll back to the last preset that actually applied (not the previous
        // selection, which may have been seq-skipped in an A→B→C queue), so
        // picking the same preset again retries the apply (the Dropdown
        // suppresses same-value changes).
        setSelected(appliedIdRef.current);
        toast.error(err, 'Could not apply the preset');
      })
      .finally(() => setApplyPending((n) => Math.max(0, n - 1)));
    applyChainRef.current = task;
  };

  return (
    <div className="preset-bar">
      <div ref={presetWrapRef}
        onFocusCapture={(event) => {
          if ((event.target as HTMLElement).closest?.('.dropdown-trigger')) focusedControlRef.current = 'preset';
        }}
        onBlurCapture={(event) => {
          if (disablingRenderRef.current) return;
          const next = event.relatedTarget as Node | null;
          if (!(next instanceof Node && presetWrapRef.current?.contains(next)) && focusedControlRef.current === 'preset') {
            focusedControlRef.current = null;
          }
        }}>
        <Dropdown label="Preset" value={selected} disabled={saving || sharedBusy}
          options={[['', 'Choose a preset'], ...presets.map((preset) => [preset.presetId, `Preset: ${preset.name}`] as const)]}
          onChange={onApply}
        />
      </div>
      <form onSubmit={onSave} className="preset-save">
        <input
          type="text"
          ref={nameInputRef}
          value={name}
          disabled={controlsDisabled}
          onFocus={() => { focusedControlRef.current = 'name'; }}
          onBlur={controlBlur}
          onChange={(e) => setName([...e.target.value].slice(0, 128).join(''))}
          placeholder="Save current as preset…"
          aria-label="Preset name"
          className="button"
        />
        <button type="submit" ref={saveBtnRef} className="button" aria-label="Save preset" disabled={!name.trim() || controlsDisabled}
          onFocus={() => { focusedControlRef.current = 'save'; }}
          onBlur={controlBlur}>
          <Save size={12} />
        </button>
      </form>
      {msg && <div role={msgError ? 'alert' : 'status'} style={{ fontSize: 11, color: 'var(--text-muted)', marginTop: 6 }}>{msg}</div>}
    </div>
  );
};
