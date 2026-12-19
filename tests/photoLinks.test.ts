// tests/photoLinks.test.ts — album names and album links shown for photos.
import { describe, expect, it } from 'vitest';
import { photoAlbumTitle, safeAlbumUrl, workshopThumbUrl } from '../src/lib/paperFormat';
import { CancelledError, toast, useFeedback } from '../src/store/feedback';

describe('photo album helpers', () => {
  it('prefers the real album title', () => {
    const photo = { albumSlug: 'day-6-dresden' };
    expect(photoAlbumTitle(photo, { 'day-6-dresden': 'Day 6 - Dresden' })).toBe('Day 6 - Dresden');
    expect(photoAlbumTitle(photo)).toBe('day 6 dresden');
  });

  it('only opens album links on the photography site', () => {
    const ok = { albumSlug: 'a', albumUrl: 'https://iantruongphotography.com/album/a' };
    expect(safeAlbumUrl(ok)).toBe('https://iantruongphotography.com/album/a');
    for (const albumUrl of [
      'https://evil.example/album/a',
      'http://iantruongphotography.com/album/a',
      'javascript:alert(1)',
      'not a url',
      'https://iantruongphotography.com.evil.example/',
    ]) {
      expect(safeAlbumUrl({ albumSlug: 'a b', albumUrl })).toBe(
        'https://iantruongphotography.com/album/a%20b',
      );
    }
  });

  it('does not report a declined confirmation as an error', () => {
    const before = useFeedback.getState().toasts.length;
    toast.error(new CancelledError());
    expect(useFeedback.getState().toasts.length).toBe(before);
  });
});

describe('workshopThumbUrl', () => {
  it('asks the Steam image CDN for a small letterboxed preview', () => {
    const out = new URL(
      workshopThumbUrl('https://images.steamusercontent.com/ugc/123/ABC/?a=1&imw=5000'),
    );
    expect(out.searchParams.get('a')).toBe('1');
    expect(out.searchParams.get('imw')).toBe('512');
    expect(out.searchParams.get('imh')).toBe('288');
    expect(out.searchParams.get('impolicy')).toBe('Letterbox');
    expect(out.toString()).toContain('imcolor=%23000000');
    expect(workshopThumbUrl('https://steamuserimages-a.akamaihd.net/ugc/1/2/')).toContain(
      'imw=512',
    );
  });

  it('leaves other hosts and bad urls alone', () => {
    for (const url of [
      'https://example.com/a.gif',
      'data:image/svg+xml,abc',
      'not a url',
      'https://evil-steamusercontent.com/x',
    ]) {
      expect(workshopThumbUrl(url)).toBe(url);
    }
  });
});
