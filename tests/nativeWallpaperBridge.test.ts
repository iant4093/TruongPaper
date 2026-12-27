import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { expect, it, vi } from 'vitest';

const platform = new URL('../src-tauri/crates/truongpaper-platform/src/', import.meta.url);
const preload = readFileSync(new URL('web-wallpaper-preload.js', platform), 'utf8');
const videoHost = readFileSync(new URL('video-wallpaper-host.html', platform), 'utf8');

it('preserves the initial frame cap and updates both old and new web players', () => {
  const applyGeneralProperties = vi.fn();
  const window = {
    __truongpaper_fps_limit: 30,
    __truongpaper_dispatch_properties: vi.fn(),
    wallpaperPropertyListener: { applyGeneralProperties },
  };
  runInNewContext(preload, { window });
  expect(window.__truongpaper_fps_limit).toBe(30);
  window.__truongpaper_dispatch_properties(null, { fps: 60 });
  expect(window.__truongpaper_fps_limit).toBe(60);
  expect(applyGeneralProperties).toHaveBeenCalledWith({ fps: 60 });
  window.__truongpaper_dispatch_properties(null, { fps: 30 });
  window.__truongpaper_dispatch_properties({ tint: { value: 'blue' } }, null);
  expect(window.__truongpaper_fps_limit).toBe(30);
});

function videoPage(mac: boolean) {
  const script = videoHost.match(/<script>([\s\S]*?)<\/script>/)?.[1];
  if (!script) throw new Error('Missing video host script');
  const signal = vi.fn();
  const location = {
    hostname: mac ? 'localhost' : 'wpe.localhost',
    href: mac ? 'wpe://localhost/video' : 'http://wpe.localhost/video',
    search: '?file=movie.mp4',
  };
  const window = Object.assign(new EventTarget(), {
    location,
    __truongpaper_signal_ready: mac ? signal : undefined,
  });
  const video = Object.assign(new EventTarget(), {
    style: {},
    paused: true,
    readyState: 0,
    play: async () => {},
    pause: vi.fn(),
  });
  const document = Object.assign(new EventTarget(), {
    body: { style: {} },
    getElementById: (id: string) => (id === 'fg-video' ? video : { style: {} }),
  });
  runInNewContext(script, {
    window,
    document,
    URL,
    URLSearchParams,
    HTMLMediaElement: { HAVE_CURRENT_DATA: 2 },
    navigator: { platform: mac ? 'MacIntel' : 'Win32' },
  });
  return { signal, location, video };
}

it('waits for a decoded video frame on Windows and reports a later playback failure', () => {
  const { location, video } = videoPage(false);
  video.dispatchEvent(new Event('loadedmetadata'));
  expect(location.href).toBe('http://wpe.localhost/video');
  video.dispatchEvent(new Event('loadeddata'));
  expect(location.href).toBe('/__truongpaper_ready__');
  video.dispatchEvent(new Event('error'));
  expect(location.href).toBe('/__truongpaper_video_error__');
});

it('uses the existing reveal handshake on Mac and reports early video failures', () => {
  const { location, video, signal } = videoPage(true);
  expect(signal).not.toHaveBeenCalled();
  video.dispatchEvent(new Event('loadeddata'));
  expect(signal).toHaveBeenCalledOnce();
  expect(location.href).toBe('wpe://localhost/video');
  const failed = videoPage(false);
  failed.video.dispatchEvent(new Event('error'));
  expect(failed.location.href).toBe('/__truongpaper_video_error__');
});
