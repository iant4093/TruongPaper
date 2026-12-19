// TruongPaper's right-click menu: the shared editing items (ContextMenu.tsx), then quick
// wallpaper controls.
import React, { useCallback } from 'react';
import { Pause, Play, Settings, SkipForward } from 'lucide-react';
import { ContextMenuHost, editItems, type ContextMenuItem } from './ContextMenu';
import { useAppStore } from '../store/useAppStore';
import { toast } from '../store/feedback';

export interface WallpaperActions {
  next: () => void;
  togglePause: () => void;
  paused: boolean;
  canNext: boolean;
  openSettings: () => void;
}

/** Next wallpaper, Pause or Resume all, Settings. */
export function wallpaperItems(actions: WallpaperActions): ContextMenuItem[] {
  return [
    {
      label: 'Next wallpaper',
      icon: <SkipForward size={14} />,
      disabled: !actions.canNext,
      run: actions.next,
    },
    {
      label: actions.paused ? 'Resume all' : 'Pause all',
      icon: actions.paused ? <Play size={14} /> : <Pause size={14} />,
      run: actions.togglePause,
    },
    { label: 'Settings', icon: <Settings size={14} />, run: actions.openSettings },
  ];
}

/** Everything a right-click on `target` offers. */
export function contextMenuItems(
  target: EventTarget | null,
  actions: WallpaperActions,
): ContextMenuItem[] {
  return [...editItems(target), ...wallpaperItems(actions)];
}

const onError = (err: unknown, title: string) => toast.error(err, title);

export const PaperContextMenu: React.FC<{ onOpenSettings: () => void }> = ({ onOpenSettings }) => {
  const appItems = useCallback(() => {
    const s = useAppStore.getState();
    const monitor = s.monitors.find((m) => m.monitorId === s.selectedMonitorId) ?? s.monitors[0];
    const kind = monitor?.activeSource.kind;
    const paused = s.monitors.length > 0 && s.monitors.every((m) => m.userPaused);
    return wallpaperItems({
      canNext: !!monitor && (kind === 'photo_api' || kind === 'playlist'),
      next: () => {
        if (monitor)
          s.playbackNext(monitor.monitorId).catch((err) =>
            toast.error(err, 'Could not go to the next one'),
          );
      },
      paused,
      togglePause: () => {
        s.setPlaybackPaused(!paused).catch((err) => toast.error(err, 'Could not change playback'));
      },
      openSettings: onOpenSettings,
    });
  }, [onOpenSettings]);
  return <ContextMenuHost appItems={appItems} onError={onError} />;
};
