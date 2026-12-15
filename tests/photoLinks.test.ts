// tests/photoLinks.test.ts — album names and album links shown for photos.
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';
import { offlinePhotosForDisplay, photoAlbumTitle, safeAlbumUrl } from '../src/lib/format';
import { CancelledError, toast, useFeedback } from '../src/store/feedback';

describe('photo album helpers', () => {
  it("round-50 #96: EMPTY-STRING title falls back to the readable slug (an own '' title is no title, exactly like an absent one)", () => {
    const photo = { albumSlug: 'day-6-dresden' };
    expect(photoAlbumTitle(photo, { 'day-6-dresden': '' })).toBe('day 6 dresden');
  });

  it('prefers the real album title', () => {
    const photo = { albumSlug: 'day-6-dresden' };
    expect(photoAlbumTitle(photo, { 'day-6-dresden': 'Day 6 - Dresden' })).toBe('Day 6 - Dresden');
    expect(photoAlbumTitle(photo)).toBe('day 6 dresden');
    expect(photoAlbumTitle(photo, { 'some-other-album': 'Other' })).toBe('day 6 dresden');
  });

  it('does not resolve prototype slugs through Object.prototype when titles are absent', () => {
    // 'constructor'/'toString'/'hasOwnProperty' as album slugs with NO own
    // title must fall back to the readable slug, never to a prototype member.
    for (const albumSlug of ['constructor', 'toString', 'hasOwnProperty', '__proto__']) {
      expect(photoAlbumTitle({ albumSlug }, {})).toBe(albumSlug.replace(/-/g, ' '));
      expect(photoAlbumTitle({ albumSlug })).toBe(albumSlug.replace(/-/g, ' '));
      expect(photoAlbumTitle({ albumSlug }, { 'some-other-album': 'Other' })).toBe(albumSlug.replace(/-/g, ' '));
    }
    // An OWN title under a prototype-named slug still wins.
    expect(photoAlbumTitle({ albumSlug: 'constructor' }, { constructor: 'Built Things' })).toBe('Built Things');
    expect(photoAlbumTitle({ albumSlug: 'toString' }, { toString: 'Stringed' })).toBe('Stringed');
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
      // Lone credentials, each isolated: username-only and password-only.
      'https://user@iantruongphotography.com/album/a',
      'https://:pw@iantruongphotography.com/album/a',
      // Lone query and lone hash, each isolated (not only combined).
      'https://iantruongphotography.com/album/a?x=1',
      'https://iantruongphotography.com/album/a#y',
      'https://iantruongphotography.com/album/a?x=1#y',
      // LONE TRAILING delimiters: a bare '?' or '#' yields empty
      // search/hash in the URL parser, so a guard on those fields alone
      // would return the href WITH the delimiter — which the shell-open
      // regex (no '?'/'#' in its charset) then refuses to open. The
      // emitted URL must be the bare canonical form, delimiter dropped.
      'https://iantruongphotography.com/album/a?',
      'https://iantruongphotography.com/album/a#',
      // An explicit non-default port is not the bare canonical host.
      'https://iantruongphotography.com:8443/album/a',
      'https://iantruongphotography.com/album/a/',
      'https://notiantruongphotography.com/album/a',
    ]) {
      expect(safeAlbumUrl({ albumSlug: 'a', albumUrl })).toBe(canonical);
    }
    // https-only, isolated: the same canonical host/path over plain http
    // (matching pathname, so scheme is the only disqualifier) falls back.
    expect(safeAlbumUrl({ albumSlug: 'a', albumUrl: 'http://iantruongphotography.com/album/a' })).toBe(canonical);
    // An explicit default port normalizes away in the URL parser, so the
    // (already canonical) href is returned unchanged.
    expect(safeAlbumUrl({ albumSlug: 'a', albumUrl: 'https://iantruongphotography.com:443/album/a' })).toBe(canonical);
    for (const albumUrl of ['https://evil.example/album/a', 'http://iantruongphotography.com/album/a', 'javascript:alert(1)', 'not a url', 'https://iantruongphotography.com.evil.example/']) {
      expect(safeAlbumUrl({ albumSlug: 'a b', albumUrl })).toBe('https://iantruongphotography.com/album/a%20b');
    }
  });

  it('every safeAlbumUrl output matches the shell-open regex in tauri.conf.json', () => {
    // The shell plugin only opens URLs matching plugins.shell.open in
    // tauri.conf.json. safeAlbumUrl's fallback is encodeURIComponent(slug),
    // which leaves ! ' ( ) * ~ unescaped — the conf charset must cover the
    // whole emitted set (incl. those sub-delims) or "visit album" silently
    // fails for such slugs. Pin the two sides together from the actual files.
    // Read tauri.conf.json relative to THIS test file (never process.cwd()),
    // so the pin passes regardless of the directory vitest runs from
    // (the uiFeatures.test.tsx readThemeCss pattern).
    const conf = JSON.parse(readFileSync(join(dirname(fileURLToPath(import.meta.url)), '../src-tauri/tauri.conf.json'), 'utf8')) as {
      plugins: { shell: { open: string } };
    };
    const shellOpen = new RegExp(conf.plugins.shell.open);
    // NEGATIVE CONTROL (round-20 #96): the positives below pass under ANY
    // loosened pattern (even `.*`), so pin the pattern STRICTLY as read
    // from config AND prove it still rejects non-canonical URLs. Loosening
    // or dropping the conf regex fails here even if every positive passes.
    expect(conf.plugins.shell.open).toBe("^(?:[Hh][Tt][Tt][Pp][Ss]?://[^\\s]+|[Ww][Ww][Ww]\\.[^\\s]+|[Mm][Aa][Ii][Ll][Tt][Oo]:[^@\\s,;?%\\/\\\\#]+@[^@\\s,;?%\\/\\\\#]+|[Ss][Tt][Ee][Aa][Mm]://[Uu][Rr][Ll]/[Cc][Oo][Mm][Mm][Uu][Nn][Ii][Tt][Yy][Ff][Ii][Ll][Ee][Pp][Aa][Gg][Ee]/[0-9]+)$");
    for (const rejected of [
      'javascript:alert(1)',
      'data:text/html;base64,PHNjcmlwdD5hbGVydCgxKTwvc2NyaXB0Pg==',
      'file:///etc/passwd',
      'https://exa mple.com/x',
      'steam://url/Other/123',
      'steam://url/CommunityFilePage/abc',
      'mailto:not-an-email',
      '',
    ]) {
      expect(shellOpen.test(rejected), rejected).toBe(false);
    }
    const slugs = ['cape-horn-11-7', 'a', "it's", 'a!b', 'a(b)', '*star*', 'a~b_1.2', 'a b', '100%', '.', '..'];
    for (const albumSlug of slugs) {
      const url = safeAlbumUrl({ albumSlug, albumUrl: 'not a url' });
      expect(shellOpen.test(url), `${albumSlug} -> ${url}`).toBe(true);
    }
    // And the canonical stored form (already-valid albumUrl) is accepted too.
    expect(shellOpen.test(safeAlbumUrl({ albumSlug: 'a', albumUrl: 'https://iantruongphotography.com/album/a' }))).toBe(true);
    // Sub-delims/reserved chars ; = & + , $ : @ / : the encodeURIComponent
    // fallback escapes them (%3B, %3D, … — all covered by the conf `%`), so
    // every fallback output must match the shell regex too.
    const reservedSlugs = ['a;b', 'a=b', 'a&b', 'a+b', 'a,b', 'a$b', 'a:b', 'a@b', 'a/b', ';', '=', '&', '+', ',', '$', ':', '@', '/'];
    for (const albumSlug of reservedSlugs) {
      const url = safeAlbumUrl({ albumSlug, albumUrl: 'not a url' });
      expect(shellOpen.test(url), `fallback ${albumSlug} -> ${url}`).toBe(true);
    }
    // As-is path: a stored albumUrl whose pathname literally equals
    // /album/<slug> is only returned as-is when the slug survives
    // encodeURIComponent unchanged (format.ts's guard) — reserved-char slugs
    // fail that guard and take the encoded fallback instead, so their raw
    // href (with unescaped ; = & + , $ : @ /) is never emitted. EVERY emitted
    // URL must match the shell regex, as-is forms included.
    // The empty slug is the degenerate case: the fallback emits the bare
    // /album/ URL, which the conf charset must still accept (the conf side
    // allows an empty final segment) or "visit album" silently fails.
    for (const albumSlug of reservedSlugs) {
      const url = safeAlbumUrl({ albumSlug, albumUrl: `https://iantruongphotography.com/album/${albumSlug}` });
      expect(shellOpen.test(url), `as-is ${albumSlug} -> ${url}`).toBe(true);
    }
    // '%'-slug in the as-is loop: '100%' does NOT survive encodeURIComponent
    // unchanged (100% → 100%25), so the as-is guard must reject the raw
    // stored href and take the encoded fallback — whose %-escape the conf
    // charset covers. (A raw `100%` segment would also match the conf `%`,
    // so the exact emitted URL is pinned, not just the regex.)
    const pctUrl = safeAlbumUrl({ albumSlug: '100%', albumUrl: 'https://iantruongphotography.com/album/100%' });
    expect(pctUrl).toBe('https://iantruongphotography.com/album/100%25');
    expect(shellOpen.test(pctUrl), `as-is 100% -> ${pctUrl}`).toBe(true);
    const lonePctUrl = safeAlbumUrl({ albumSlug: '%', albumUrl: 'https://iantruongphotography.com/album/%' });
    expect(lonePctUrl).toBe('https://iantruongphotography.com/album/%25');
    expect(shellOpen.test(lonePctUrl), `as-is % -> ${lonePctUrl}`).toBe(true);
    // Empty slug: safeAlbumUrl('') emits the bare /album/ fallback (and the
    // stored /album/ as-is form likewise) — both must match the shell regex.
    const emptyFallback = safeAlbumUrl({ albumSlug: '', albumUrl: 'not a url' });
    expect(emptyFallback).toBe('https://iantruongphotography.com/album/');
    expect(shellOpen.test(emptyFallback), `empty fallback -> ${emptyFallback}`).toBe(true);
    const emptyAsIs = safeAlbumUrl({ albumSlug: '', albumUrl: 'https://iantruongphotography.com/album/' });
    expect(shellOpen.test(emptyAsIs), `empty as-is -> ${emptyAsIs}`).toBe(true);
    // Dot-segment slugs: '.'/'..' must be emitted DOUBLE-encoded (%252E
    // form, round-50 prod), not verbatim and not single-encoded — a bare
    // `/album/.` or `/album/..` final segment is resolved away by URL
    // normalization when opened (to `/album/` resp. `/`), and a single
    // `%2E` segment is itself a dot segment after one decode. The
    // %-escaped dots also satisfy the conf charset. (encodeURIComponent
    // alone leaves '.' unescaped, so the encoder special-cases pure dot
    // slugs.)
    for (const [albumSlug, encoded] of [['.', '%252E'], ['..', '%252E%252E']] as const) {
      const url = safeAlbumUrl({ albumSlug, albumUrl: 'not a url' });
      expect(url, albumSlug).toBe(`https://iantruongphotography.com/album/${encoded}`);
      expect(shellOpen.test(url), `${albumSlug} -> ${url}`).toBe(true);
      // Stored verbatim-dot and stored encoded forms both fall back to the
      // same encoded canonical link (neither is returned as-is).
      expect(safeAlbumUrl({ albumSlug, albumUrl: `https://iantruongphotography.com/album/${albumSlug}` })).toBe(url);
      expect(safeAlbumUrl({ albumSlug, albumUrl: `https://iantruongphotography.com/album/${encoded}` })).toBe(url);
    }
    // Lone trailing '?'/'#': whatever safeAlbumUrl emits for those stored
    // forms must match the shell-open regex (a returned delimiter form
    // would make "visit album" silently fail at the shell plugin).
    for (const albumUrl of [
      'https://iantruongphotography.com/album/a?',
      'https://iantruongphotography.com/album/a#',
    ]) {
      const url = safeAlbumUrl({ albumSlug: 'a', albumUrl });
      expect(url, albumUrl).toBe('https://iantruongphotography.com/album/a');
      expect(shellOpen.test(url), `${albumUrl} -> ${url}`).toBe(true);
    }
  });

  it('lone-surrogate slugs never throw: unpaired surrogates are replaced (U+FFFD) before encoding', () => {
    // encodeURIComponent throws URIError on unpaired surrogates; the
    // fallback encoder must sanitize first so a crafted slug cannot crash
    // the caller (the pre-fix fallback escaped safeAlbumUrl's try/catch).
    // NOTE (round-19): the production fix in format.ts
    // (sanitizeLoneSurrogates/encodeAlbumSlug) landed alongside these pins —
    // unpaired halves become U+FFFD, percent-encoded %EF%BF%BD.
    for (const [albumSlug, encoded] of [
      ['\uD800', '%EF%BF%BD'],
      ['a\uDC00b', 'a%EF%BF%BDb'],
      ['\uD800\uD800x', '%EF%BF%BD%EF%BF%BDx'],
      ['x\uDC00', 'x%EF%BF%BD'],
    ] as const) {
      let url = '';
      expect(() => { url = safeAlbumUrl({ albumSlug, albumUrl: 'not a url' }); }, JSON.stringify(albumSlug)).not.toThrow();
      expect(url, JSON.stringify(albumSlug)).toBe(`https://iantruongphotography.com/album/${encoded}`);
      // Stored-form path likewise: no throw, same canonical fallback.
      expect(() => safeAlbumUrl({ albumSlug, albumUrl: `https://iantruongphotography.com/album/${albumSlug}` })).not.toThrow();
      expect(safeAlbumUrl({ albumSlug, albumUrl: `https://iantruongphotography.com/album/${albumSlug}` }))
        .toBe(`https://iantruongphotography.com/album/${encoded}`);
    }
    // Contrast: a VALID surrogate pair (astral character) is NOT replaced —
    // it encodes as its normal UTF-8 percent form.
    expect(safeAlbumUrl({ albumSlug: '\uD83D\uDE00', albumUrl: 'not a url' }))
      .toBe('https://iantruongphotography.com/album/%F0%9F%98%80');
  });

  it('round-45 #96: reserved-char EXACT encoding asserts — full canonical URL equality for combined reserved, unicode, and unreserved-mark slugs', () => {
    // Combined reserved set in ONE slug: every reserved char is
    // percent-encoded exactly once; unreserved marks (! ~ * ' ( )) pass
    // through encodeURIComponent verbatim. Hardcoded literals (never
    // derived via encodeURIComponent in the test) so a double-encode or
    // under-encode mutant fails string equality.
    expect(safeAlbumUrl({
      albumSlug: "a?b#c d&e=f+g%h/i\\j:k;l@m,n$o!p~q*r's(t)u",
      albumUrl: 'not a url',
    })).toBe("https://iantruongphotography.com/album/a%3Fb%23c%20d%26e%3Df%2Bg%25h%2Fi%5Cj%3Ak%3Bl%40m%2Cn%24o!p~q*r's(t)u");
    // Unicode slug: UTF-8 percent-encoding per code point.
    expect(safeAlbumUrl({ albumSlug: 'café-☃-日本', albumUrl: 'not a url' }))
      .toBe('https://iantruongphotography.com/album/caf%C3%A9-%E2%98%83-%E6%97%A5%E6%9C%AC');
    // Pure unreserved-mark slug (incl. dots that are not a pure-dot slug):
    // encodeURIComponent leaves the segment byte-identical.
    expect(safeAlbumUrl({ albumSlug: "AZaz09-_.!~*'()", albumUrl: 'not a url' }))
      .toBe("https://iantruongphotography.com/album/AZaz09-_.!~*'()");
  });

  it('does not report a declined confirmation as an error', () => {
    const before = useFeedback.getState().toasts.length;
    toast.error(new CancelledError());
    expect(useFeedback.getState().toasts.length).toBe(before);
  });
});

// Round-54 #96: offlinePhotosForDisplay isPortrait legs — orientation
// filtering is decided by ONE guarded boolean read: a throwing getter or
// a non-boolean value reads as UNKNOWN orientation → the whole plain
// queue passes unfiltered (never filters everything out); a boolean
// keeps matching + unknown-size rows and drops the rest (a square is
// landscape by the height>width rule: kept there, dropped on portrait);
// matchOrientation=false never reads the getter.
describe('round-54 #96 offlinePhotosForDisplay isPortrait', () => {
  const portrait = { id: 'p-portrait', width: 100, height: 200 };
  const landscape = { id: 'p-landscape', width: 200, height: 100 };
  const square = { id: 'p-square', width: 100, height: 100 };
  const unknown = { id: 'p-unknown' };
  const zeroSize = { id: 'p-zero', width: 0, height: 100 };
  const statusWith = (unusedQueue: unknown[]) => ({ unusedQueue } as never);
  const ids = (rows: Array<{ id: string }>) => rows.map((r) => r.id);

  it('boolean isPortrait=true keeps portrait + unknown-size rows, drops landscape AND square', () => {
    const queue = [portrait, landscape, square, unknown, zeroSize];
    expect(ids(offlinePhotosForDisplay(statusWith(queue), { isPortrait: true } as never, true)))
      .toEqual(['p-portrait', 'p-unknown', 'p-zero']);
  });

  it('boolean isPortrait=false keeps landscape + square (height>width is false, matching landscape) + unknown-size rows, drops portrait', () => {
    const queue = [portrait, landscape, square, unknown, zeroSize];
    expect(ids(offlinePhotosForDisplay(statusWith(queue), { isPortrait: false } as never, true)))
      .toEqual(['p-landscape', 'p-square', 'p-unknown', 'p-zero']);
  });

  it('non-boolean isPortrait values read as unknown orientation → queue passes UNFILTERED', () => {
    const queue = [portrait, landscape, square, unknown];
    for (const isPortrait of ['yes', 1, 0, null, undefined, {}, []]) {
      expect(
        ids(offlinePhotosForDisplay(statusWith(queue), { isPortrait } as never, true)),
        `isPortrait=${JSON.stringify(isPortrait)}`,
      ).toEqual(['p-portrait', 'p-landscape', 'p-square', 'p-unknown']);
    }
  });

  it('throwing isPortrait getter → unfiltered queue, no throw escapes', () => {
    const queue = [portrait, landscape, square, unknown];
    const monitor: Record<string, unknown> = {};
    Object.defineProperty(monitor, 'isPortrait', {
      configurable: true,
      get() { throw new Error('isPortrait getter exploded54'); },
    });
    expect(() => offlinePhotosForDisplay(statusWith(queue), monitor as never, true)).not.toThrow();
    expect(ids(offlinePhotosForDisplay(statusWith(queue), monitor as never, true)))
      .toEqual(['p-portrait', 'p-landscape', 'p-square', 'p-unknown']);
  });

  it('matchOrientation=false and missing monitor never READ isPortrait (counting getter stays at zero) and pass the queue unfiltered', () => {
    const queue = [portrait, landscape];
    let reads = 0;
    const monitor: Record<string, unknown> = {};
    Object.defineProperty(monitor, 'isPortrait', {
      configurable: true,
      get() { reads += 1; return true; },
    });
    expect(ids(offlinePhotosForDisplay(statusWith(queue), monitor as never, false)))
      .toEqual(['p-portrait', 'p-landscape']);
    expect(reads).toBe(0);
    expect(ids(offlinePhotosForDisplay(statusWith(queue), undefined, true)))
      .toEqual(['p-portrait', 'p-landscape']);
    expect(reads).toBe(0);
  });

  it('a row whose width getter THROWS is skipped while sized siblings still filter', () => {
    const hostile: Record<string, unknown> = { id: 'p-hostile', height: 300 };
    Object.defineProperty(hostile, 'width', {
      configurable: true,
      get() { throw new Error('width getter exploded54'); },
    });
    const queue = [hostile, portrait, landscape];
    expect(ids(offlinePhotosForDisplay(statusWith(queue), { isPortrait: true } as never, true)))
      .toEqual(['p-portrait']);
  });

  it('round-55 #96: queue sanitization — non-array queues (null status, missing/null/string/object unusedQueue, throwing unusedQueue getter) all read as EMPTY, never a throw', () => {
    const monitor = { isPortrait: true } as never;
    expect(offlinePhotosForDisplay(null, monitor, true)).toEqual([]);
    expect(offlinePhotosForDisplay(undefined as never, monitor, true)).toEqual([]);
    expect(offlinePhotosForDisplay(statusWith(null as never), monitor, true)).toEqual([]);
    expect(offlinePhotosForDisplay(statusWith(undefined as never), monitor, true)).toEqual([]);
    expect(offlinePhotosForDisplay(statusWith('not-a-queue' as never), monitor, true)).toEqual([]);
    expect(offlinePhotosForDisplay(statusWith({ 0: portrait, length: 1 } as never), monitor, true)).toEqual([]);
    const hostileStatus: Record<string, unknown> = {};
    Object.defineProperty(hostileStatus, 'unusedQueue', {
      configurable: true,
      get() { throw new Error('unusedQueue getter exploded55'); },
    });
    expect(() => offlinePhotosForDisplay(hostileStatus as never, monitor, true)).not.toThrow();
    expect(offlinePhotosForDisplay(hostileStatus as never, monitor, true)).toEqual([]);
  });

  it('round-55 #96: row sanitization — null/primitive/array/class-instance/revoked-proxy rows are SKIPPED (plain siblings kept by identity), and a hostile iteration step keeps only the prefix read before it', () => {
    const plain = { id: 'p-plain55', width: 100, height: 200 };
    class FakePhoto { id = 'p-class55'; width = 100; height = 200; }
    const { proxy: revoked, revoke } = Proxy.revocable({ id: 'p-revoked55' }, {});
    revoke();
    const queue = [null, 42, 'row55', [portrait], new FakePhoto(), revoked, plain] as never[];
    const out = offlinePhotosForDisplay(statusWith(queue), undefined, false);
    expect(out).toEqual([plain]);
    expect(out[0]).toBe(plain);
    // Hostile iteration step: index 1 getter throws mid-iteration — prefix kept.
    const hostileQueue: unknown[] = [plain, portrait];
    Object.defineProperty(hostileQueue, '1', {
      configurable: true,
      get() { throw new Error('queue index exploded55'); },
    });
    (hostileQueue as unknown[]).length = 2;
    expect(() => offlinePhotosForDisplay(statusWith(hostileQueue), undefined, false)).not.toThrow();
    expect(offlinePhotosForDisplay(statusWith(hostileQueue), undefined, false)).toEqual([plain]);
  });

  it('round-55 #96: dimension sanitization — NaN/string dimensions read as UNKNOWN size (kept for both orientations), while Infinity dimensions are KNOWN sizes that filter by the comparison', () => {
    const nanRow = { id: 'p-nan55', width: Number.NaN, height: 100 };
    const stringRow = { id: 'p-string55', width: '100', height: 200 };
    const infWidth = { id: 'p-inf55', width: Number.POSITIVE_INFINITY, height: 100 };
    const queue = [nanRow, stringRow, infWidth, portrait, landscape];
    // Portrait monitor: unknown-size rows pass; Infinity-width (height>width
    // false) reads landscape and drops.
    expect(ids(offlinePhotosForDisplay(statusWith(queue), { isPortrait: true } as never, true)))
      .toEqual(['p-nan55', 'p-string55', 'p-portrait']);
    // Landscape monitor: unknown pass; Infinity-width kept as landscape.
    expect(ids(offlinePhotosForDisplay(statusWith(queue), { isPortrait: false } as never, true)))
      .toEqual(['p-nan55', 'p-string55', 'p-inf55', 'p-landscape']);
  });
});
