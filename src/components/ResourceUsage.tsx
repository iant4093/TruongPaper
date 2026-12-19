import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import type { RuntimeMemoryUsage } from '../types/ipc';
import { usePageVisible } from '../lib/hooks';

/**
 * The main process's resident RAM for the sidebar's status card, read every 3 s while Studio is
 * on screen. Polls only one native counter; no process enumeration or system-wide telemetry.
 */
export function useResidentMemory(): number | null {
  const [ram, setRam] = useState<number | null>(null);
  // Studio closed to the tray is hidden: stop polling until it is shown again.
  const visible = usePageVisible();
  useEffect(() => {
    if (!visible) return;
    let disposed = false;
    let timer: ReturnType<typeof setTimeout>;
    const sample = async () => {
      try {
        const usage = await invoke<RuntimeMemoryUsage>('runtime_get_memory_usage');
        if (!disposed) setRam(Number.isFinite(usage.residentBytes) ? usage.residentBytes : null);
      } catch {
        if (!disposed) setRam(null);
      }
      if (!disposed) timer = setTimeout(() => void sample(), 3000);
    };
    void sample();
    return () => {
      disposed = true;
      clearTimeout(timer);
    };
  }, [visible]);
  return ram;
}
