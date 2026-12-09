import { Dropdown } from './Dropdown';
// src/components/PresetBar.tsx
// "[Choose a preset v]" selector above the Live Inspector, backed by
// `wallpaper_save_preset` / `wallpaper_apply_preset`.
import React, { useRef, useState } from 'react';
import { Save } from 'lucide-react';
import { errorMessage, useAppStore } from '../store/useAppStore';
import { toast } from '../store/feedback';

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
  const setName = (value: string) => { nameRef.current = value; setNameState(value); };
  const setSelected = (value: string) => { selectedRef.current = value; setSelectedState(value); };

  const onSave = async (e: React.FormEvent) => {
    e.preventDefault();
    const submittedName = nameRef.current.trim();
    if (!submittedName || saving) return;
    const selectedAtStart = selectedRef.current;
    setSaving(true);
    try {
      const preset = await savePreset(wallpaperId, submittedName);
      // Apply the completion only to fields the user has not touched during the flight.
      if (nameRef.current.trim() === submittedName) setName('');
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

  const onApply = (presetId: string) => {
    const previous = selectedRef.current;
    setSelected(presetId);
    if (!presetId) return;
    const seq = ++applySeq.current;
    applyPreset(wallpaperId, presetId)
      .catch((err) => {
        if (seq !== applySeq.current) return;
        // Roll the selection back so picking the same preset again retries the apply
        // (the Dropdown suppresses same-value changes).
        setSelected(previous);
        toast.error(err, 'Could not apply the preset');
      });
  };

  return (
    <div className="preset-bar">
      <Dropdown label="Preset" value={selected}
        options={[['', 'Choose a preset'], ...presets.map((preset) => [preset.presetId, `Preset: ${preset.name}`] as const)]}
        onChange={onApply}
      />
      <form onSubmit={onSave} className="preset-save">
        <input
          type="text"
          value={name}
          disabled={saving}
          onChange={(e) => setName(e.target.value)}
          placeholder="Save current as preset…"
          aria-label="Preset name"
          className="button"
        />
        <button type="submit" className="button" aria-label="Save preset" disabled={!name.trim() || saving}>
          <Save size={12} />
        </button>
      </form>
      {msg && <div role={msgError ? 'alert' : 'status'} style={{ fontSize: 11, color: 'var(--text-muted)', marginTop: 6 }}>{msg}</div>}
    </div>
  );
};
