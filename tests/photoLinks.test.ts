// tests/photoLinks.test.ts — album names and album links shown for photos.
import { describe, expect, it } from 'vitest';
import { photoAlbumTitle, safeAlbumUrl } from '../src/lib/format';
import { CancelledError, toast, useFeedback } from '../src/store/feedback';

describe('photo album helpers', () => {
  it('prefers the real album title', () => {
    const photo = { albumSlug: 'day-6-dresden' };
    expect(photoAlbumTitle(photo, { 'day-6-dresden': 'Day 6 - Dresden' })).toBe('Day 6 - Dresden');
    expect(photoAlbumTitle(photo)).toBe('day 6 dresden');
    expect(photoAlbumTitle(photo, { 'some-other-album': 'Other' })).toBe('day 6 dresden');
  });

  it('only opens the canonical bare-host album link, like the Rust-built URLs', () => {
    // Canonical form (what the backend constructs and stores):
    // https://iantruongphotography.com/album/<slug> — bare host, /album/ path.
    const ok = { albumSlug: 'a', albumUrl: 'https://iantruongphotography.com/album/a' };
    expect(safeAlbumUrl(ok)).toBe('https://iantruongphotography.com/album/a');
    // Host case is normalized by URL parsing, path case is kept.
    expect(safeAlbumUrl({ albumSlug: 'A', albumUrl: 'https://IANTRUONGPHOTOGRAPHY.COM/album/A' })).toBe('https://iantruongphotography.com/album/A');
    // Anything broader than the canonical form falls back to the canonical
    // link built from the photo's own slug, instead of being opened as-is:
    // subdomains, non-album paths, another album's slug, embedded
    // credentials (the Rust image-URL validator rejects those too), and
    // query/fragment/trailing-slash variants.
    const canonical = 'https://iantruongphotography.com/album/a';
    for (const albumUrl of [
      'https://www.iantruongphotography.com/album/a',
      'https://photos-api.iantruongphotography.com/album/a',
      'https://iantruongphotography.com/somewhere/a',
      'https://iantruongphotography.com/album/other-album',
      'https://user:pw@iantruongphotography.com/album/a',
      'https://iantruongphotography.com/album/a?x=1#y',
      'https://iantruongphotography.com/album/a/',
      'https://notiantruongphotography.com/album/a',
    ]) {
      expect(safeAlbumUrl({ albumSlug: 'a', albumUrl })).toBe(canonical);
    }
    for (const albumUrl of ['https://evil.example/album/a', 'http://iantruongphotography.com/album/a', 'javascript:alert(1)', 'not a url', 'https://iantruongphotography.com.evil.example/']) {
      expect(safeAlbumUrl({ albumSlug: 'a b', albumUrl })).toBe('https://iantruongphotography.com/album/a%20b');
    }
  });

  it('does not report a declined confirmation as an error', () => {
    const before = useFeedback.getState().toasts.length;
    toast.error(new CancelledError());
    expect(useFeedback.getState().toasts.length).toBe(before);
  });
});
