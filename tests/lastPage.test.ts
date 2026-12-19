// @vitest-environment jsdom
import { describe, expect, it } from 'vitest';
import { forgetLastPage, initialPage, rememberPage } from '../src/lib/lastPage';

const pages = ['all', 'photos', 'workshop', 'playlists', 'monitors', 'settings'] as const;

describe('last page', () => {
  it('reopens the page it was closed on, but never Settings', () => {
    expect(initialPage(pages, 'all')).toBe('all');
    rememberPage('playlists');
    expect(initialPage(pages, 'all')).toBe('playlists');
    rememberPage('settings');
    expect(initialPage(pages, 'all')).toBe('playlists');
    forgetLastPage();
    expect(initialPage(pages, 'all')).toBe('all');
  });
});
