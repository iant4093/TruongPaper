import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { spectrum, type Bands } from './runtime';

export function useSpectrum(active: boolean) {
  const [bands, update] = useState<Bands>();
  const [status, setStatus] = useState<'starting' | 'listening' | 'unavailable'>('starting');
  useEffect(() => {
    if (!active) return;
    let alive = true,
      timer = 0;
    const started = performance.now();
    const read = async () => {
      try {
        const bins = await invoke<number[] | null>('creator_audio_sample');
        if (!alive) return;
        update(bins?.length ? spectrum(bins) : undefined);
        setStatus(
          bins?.length
            ? 'listening'
            : bins === null || performance.now() - started > 5000
              ? 'unavailable'
              : 'starting',
        );
      } catch {
        if (alive) {
          update(undefined);
          setStatus('unavailable');
        }
      }
      if (alive) timer = window.setTimeout(read, 65);
    };
    void read();
    return () => {
      alive = false;
      window.clearTimeout(timer);
      void invoke('creator_audio_sample', { stop: true }).catch(() => {});
    };
  }, [active]);
  return { bands: active ? bands : undefined, status };
}
export type Meter = ReturnType<typeof useSpectrum>;
