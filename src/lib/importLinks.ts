type ImportTarget =
  | { kind: 'steam_workshop'; workshopId: string }
  | { kind: 'photo_album'; albumSlug: string };

const STEAM_HOSTS = new Set(['steamcommunity.com', 'www.steamcommunity.com']);

/** Mirrors backend `normalize_workshop_id`: ASCII digits, leading zeros stripped,
 *  result 6–12 digits and non-zero (all-zero rejected). Returns the canonical id. */
const normalizeWorkshopId = (s: string): string | null => {
  if (!/^\d+$/.test(s)) return null;
  const stripped = s.replace(/^0+/, '');
  return stripped.length >= 6 && stripped.length <= 12 ? stripped : null;
};

/** Nested `steam://openurl/` wrappers are capped like the backend parser. */
const MAX_STEAM_URL_DEPTH = 4;

/**
 * Steam Workshop id from a raw id, an http(s)/scheme-less steamcommunity.com
 * filedetails link, or a steam:// CommunityFilePage/openurl URI. Mirrors the
 * backend authority (`workshop_id.rs`): hosts are matched exactly (no substring
 * hosts like `notsteamcommunity.com`), paths must be the filedetails pages, and
 * the id query value must be exactly 6–12 digits with nothing trailing it.
 */
export function parseSteamWorkshopId(raw: string): string | null {
  return parseSteamWorkshopIdDepth(raw, 0);
}

function parseSteamWorkshopIdDepth(raw: string, depth: number): string | null {
  if (depth > MAX_STEAM_URL_DEPTH) return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const normalized = normalizeWorkshopId(trimmed);
  if (normalized) return normalized;

  const lowered = trimmed.toLowerCase();
  // Scheme detection looks only at the scheme position (mirrors
  // `workshop_id.rs`): a `://` later in the query/fragment (e.g.
  // `?searchtext=https://...` on a scheme-less link) must not suppress the
  // `https://` prefix — `includes('://')` anywhere sent such links to
  // `new URL()` as relative references, which always throw.
  const schemeColon = trimmed.indexOf('://');
  const hasScheme = schemeColon >= 0
    && !/[/?#]/.test(trimmed.slice(0, schemeColon));
  const schemeLessHost = lowered.startsWith('steamcommunity.com/')
    || lowered.startsWith('www.steamcommunity.com/');
  let candidate: string;
  if (schemeLessHost && !hasScheme) {
    candidate = `https://${trimmed}`;
  } else if (hasScheme) {
    candidate = trimmed;
  } else {
    return null;
  }

  let parsed: URL;
  try {
    parsed = new URL(candidate);
  } catch {
    return null;
  }

  if (parsed.protocol === 'http:' || parsed.protocol === 'https:') {
    if (!STEAM_HOSTS.has(parsed.hostname.toLowerCase())) return null;
    const path = parsed.pathname.toLowerCase();
    const prefixes = ['/sharedfiles/filedetails', '/workshop/filedetails'];
    const pathOk = prefixes.some((prefix) => path === prefix || path.startsWith(`${prefix}/`));
    if (!pathOk) return null;
    // Only the first `id` value counts (backend `query_pairs().find(...)`): a later
    // valid duplicate must not rescue a first value that is malformed.
    const firstId = parsed.searchParams.get('id');
    return firstId === null ? null : normalizeWorkshopId(firstId);
  }

  if (parsed.protocol === 'steam:') {
    const host = parsed.hostname.toLowerCase();
    if (host === 'url') {
      const segments = parsed.pathname.split('/').slice(1);
      if (!segments[0] || segments[0].toLowerCase() !== 'communityfilepage') return null;
      const id = segments[1] ?? '';
      if (segments.slice(2).some((seg) => seg !== '')) return null;
      return normalizeWorkshopId(id);
    }
    if (host === 'openurl') {
      const prefix = 'steam://openurl/';
      if (!lowered.startsWith(prefix)) return null;
      // Mirror the backend (`workshop_id.rs`) preprocessing exactly before the
      // nested-steam guard/recursion: remove ALL tab/LF/CR anywhere, then trim the
      // UNION of the backend's `c <= ' '` set (every C0 control up to space:
      // U+0000-0008, U+000E-001F after the tab/LF/CR removal above, plus U+000B/C
      // and space) and the JS trim set (NBSP/FEFF/LS/PS plus every Unicode `Zs`
      // separator; U+0085 stays untrimmed on both sides). The same trimmed `rest`
      // feeds both the nested-`steam://` guard and the recursive parse, so a
      // C0-padded wrapper is caught / accepted exactly like the backend.
      const jsTrimClass = '[\\u0000-\\u0020\\u00a0\\ufeff\\u2028\\u2029\\u1680\\u2000-\\u200a\\u202f\\u205f\\u3000]';
      const rest = candidate.slice(prefix.length)
        .replace(/[\t\n\r]/g, '')
        .replace(new RegExp(`^${jsTrimClass}+`), '')
        .replace(new RegExp(`${jsTrimClass}+$`), '');
      if (rest.toLowerCase().startsWith('steam://')) return null;
      return parseSteamWorkshopIdDepth(rest, depth + 1);
    }
    return null;
  }

  return null;
}

/** Rust `str::trim` whitespace set (Unicode White_Space): includes U+0085 (NEL),
 *  excludes U+FEFF — the reverse of JS `trim()` on those two. The backend album
 *  parser (`parse_album_slug`) trims with this set, while the workshop parser
 *  (`workshop_id.rs`) deliberately uses the JS trim set above. */
const RUST_TRIM_CLASS = '[\\u0009-\\u000d\\u0020\\u0085\\u00a0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]';
function rustTrim(value: string): string {
  return value
    .replace(new RegExp(`^${RUST_TRIM_CLASS}+`), '')
    .replace(new RegExp(`${RUST_TRIM_CLASS}+$`), '');
}

/** Union trim for guard comparison: the Rust trim set PLUS U+FEFF (which
 *  JS `trim()` removes but Rust keeps) PLUS the remaining C0 controls
 *  (U+0000–U+001F beyond tab/LF/VT/FF/CR — a percent-decoded `%00`/`%01`
 *  padding a marker segment must not slip it past the guard either). A
 *  FEFF-padded marker segment (`\uFEFFfiledetails\uFEFF`, or its
 *  `%EF%BB%BF` spelling once decoded) must still compare equal to its
 *  marker instead of slipping past the guard on spelling alone. One
 *  regex pass over the union class also trims alternating
 *  FEFF/Rust-whitespace/C0 edges. */
const unionTrimGuardPart = (part: string): string =>
  part
    .replace(/^[\u0000-\u001f \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000\ufeff]+/, '')
    .replace(/[\u0000-\u001f \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000\ufeff]+$/, '');

/** One guard segment normalized for marker comparison: percent-decode it
 *  FIRST (so `%73haredfiles`, `file%64etails` and `%20`-padded spellings
 *  compare equal to their plain markers), THEN strip tab/LF/CR and split
 *  on separators (`/` and `\`): a decoded tab (`shared%09files`,
 *  `file%0adetails`) must vanish so the marker rejoins, and a decoded
 *  separator (`sharedfiles%2ffiledetails`, `sharedfiles%5cfiledetails`)
 *  must become a segment boundary (the caller flat-maps the `/`-joined
 *  result back into segments) instead of hiding inside one segment.
 *  Each resulting piece is union-trimmed (Rust set + FEFF) and lowercased. A malformed
 *  percent sequence degrades to a byte-wise `%XX` decode (ASCII markers
 *  still match) instead of throwing out of the guard. */
const normalizeGuardSegment = (seg: string): string => {
  let decoded: string;
  try {
    decoded = decodeURIComponent(seg);
  } catch {
    decoded = seg.replace(/%([0-9a-fA-F]{2})/g, (_m, hex: string) =>
      String.fromCharCode(Number.parseInt(hex, 16)));
  }
  return decoded
    .replace(/[\t\n\r]/g, '')
    .replace(/\\/g, '/')
    .split('/')
    .map((part) => unionTrimGuardPart(part).toLowerCase())
    .join('/');
};

/** URL-normalized form of a raw import-link path for the failed-workshop
 *  terminal guard below: backslash separators become `/` (as the URL
 *  parser does for special schemes), and dot segments (`.`/`..`, including
 *  the `%2e` spellings the URL parser also treats as dots) are resolved
 *  segment-wise — so `/sharedfiles/./filedetails`, `//sharedfiles//..`
 *  collapses, `sharedfiles\filedetails` and `steam:\url\communityfilepage`
 *  match the same workshop markers the workshop parser itself would see
 *  after `new URL()` normalization, instead of slipping past the guard on
 *  separator/dot spelling and falling through to the album parser. A
 *  leading `/` (the empty first segment) is never popped by `..`. */
const normalizeGuardPath = (pathOnly: string): string => {
  // TAB/LF/CR are removed EVERYWHERE (as the URL parser removes them), so a
  // marker spelled `file\t...\ndetails` still matches the guard.
  const slashed = pathOnly.replace(/[\t\n\r]/g, '').replace(/\\/g, '/');
  const out: string[] = [];
  for (const seg of slashed.split('/')) {
    const lowered = seg.toLowerCase();
    const isDot = lowered === '.' || lowered === '%2e';
    const isDotDot = lowered === '..' || lowered === '.%2e' || lowered === '%2e.' || lowered === '%2e%2e';
    if (isDotDot) {
      const onlyLeadingSlash = out.length === 1 && out[0] === '';
      if (out.length > 0 && !onlyLeadingSlash) out.pop();
      continue;
    }
    if (isDot) continue;
    out.push(seg);
  }
  // Trailing separators (including ones that arrived as backslashes, which
  // the pre-normalization strip cannot see) never form the terminal segment.
  // Rust-trim trailing whitespace BEFORE the slash strip: a whitespace-only
  // final segment (`filedetails/ `, `filedetails/\u0085`) must not shield the
  // trailing separator (or leave an empty terminal segment) in the guard.
  return rustTrim(out.join('/')).replace(/\/+$/, '');
};

export function parseImportLink(raw: string): ImportTarget | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;

  const workshopId = parseSteamWorkshopId(trimmed);
  if (workshopId) {
    return { kind: 'steam_workshop', workshopId };
  }

  // Album matching is a literal port of the backend `parse_album_slug`
  // (truongpaper-core models.rs): Rust-trim, cut at the first `?`/`#`
  // FIRST, strip trailing slashes, take the segment after the FIRST
  // `/album/` (else after the last `/`, else the whole input) with any
  // further path segment rejecting, Rust-trim + lowercase the segment,
  // and accept only ASCII letters/digits/`-` within the hyphen shape and
  // 256-char cap. A regex approximation diverged:
  // case-insensitive `[a-z]` folds ſ to s (the backend rejects it), the
  // host-anchored pattern rejected inputs the backend accepts (any `/album/`
  // segment, bare slugs without a hyphen), and it allowed slashes before the
  // query cut that the backend's slash-strip-then-cut order rejects.
  // `toLowerCase` matches Rust here: Kelvin sign folds to `k` on both sides,
  // while ſ/ı stay non-ASCII and fail the final character check.
  // A workshop URL whose id failed to parse must not fall through to the
  // album parser: with the query cut first (backend order), its terminal
  // `filedetails`/`CommunityFilePage` segment would otherwise become a
  // bogus album slug. A trailing extra segment after the id still falls
  // through (backend-accepted album form).
  // Rust-trim the query-cut path BEFORE stripping trailing slashes (same
  // shield as in `normalizeGuardPath`): trailing whitespace after the last
  // separator must not defeat the strip and hide the terminal segment.
  const pathOnly = rustTrim(trimmed.split(/[?#]/)[0] ?? '').replace(/\/+$/, '');
  // The guard runs on the URL-NORMALIZED path (backslash separators and
  // dot segments resolved, see `normalizeGuardPath`): a failed-workshop
  // URL spelled `/sharedfiles/./filedetails`, `sharedfiles\filedetails`
  // or `steam:\url\communityfilepage` must not slip past the marker checks
  // on spelling alone and have its terminal segment become a bogus album.
  const guardPath = normalizeGuardPath(pathOnly);
  const guardSegments = guardPath.split('/');
  // Per-segment normalization (percent-decode + Rust-trim + lowercase): a
  // whitespace/NEL-padded (`filedetails\u0085?…`) or percent-encoded
  // (`%73haredfiles`, `file%64etails`, `%20`-padded) segment still compares
  // equal to its marker instead of slipping past the guard on spelling
  // alone. The terminal segment is the last NON-EMPTY normalized segment
  // (a trailing whitespace-only segment never forms the terminal).
  // Flat-map: a segment that percent-decodes to contain a separator
  // (`sharedfiles%2ffiledetails`) normalizes to `/`-joined pieces, which
  // are separate guard segments again.
  const normalizedGuardSegments = guardSegments.flatMap((seg) => normalizeGuardSegment(seg).split('/'));
  let lastSeg = '';
  for (let i = normalizedGuardSegments.length - 1; i >= 0; i -= 1) {
    if (normalizedGuardSegments[i]) { lastSeg = normalizedGuardSegments[i]; break; }
  }
  // The terminal guard applies ONLY when the path otherwise looks like a
  // workshop URL: it contains a `sharedfiles` path segment (anywhere,
  // including at the path start), a `workshop` segment immediately before
  // `filedetails`, or a `CommunityFilePage` segment precedes the terminal
  // segment. A bare slug, or a host-root `/album/filedetails`, has no
  // workshop marker and still resolves as an album via `parseAlbumSlug`
  // below.
  const asciiLowerPath = guardPath.replace(/[A-Z]/g, (c) => c.toLowerCase());
  // Adjacency is judged on NON-EMPTY segments only: an empty segment
  // (`workshop//filedetails`, a whitespace-only piece that normalized to
  // '') between `workshop` and `filedetails` must not break the pair and
  // let the failed-workshop URL slip past the guard into the album parser.
  const nonEmptyGuardSegments = normalizedGuardSegments.filter((seg) => seg !== '');
  const hasWorkshopPathMarker = normalizedGuardSegments.includes('sharedfiles')
    || nonEmptyGuardSegments.some((seg, i) => seg === 'workshop' && nonEmptyGuardSegments[i + 1] === 'filedetails')
    || normalizedGuardSegments.slice(0, -1).includes('communityfilepage')
    || (asciiLowerPath.includes('steam:') && normalizedGuardSegments.includes('communityfilepage'))
    || (lastSeg === 'communityfilepage' && guardPath.includes('/') && !normalizedGuardSegments.slice(0, -1).includes('album'));
  if (hasWorkshopPathMarker && (lastSeg === 'filedetails' || lastSeg === 'communityfilepage')) return null;

  const albumSlug = parseAlbumSlug(raw);
  if (albumSlug) {
    return { kind: 'photo_album', albumSlug };
  }

  return null;
}

/** Literal port of backend `parse_album_slug` (see `parseImportLink`):
 *  query/fragment cut FIRST, trailing slashes stripped, FIRST `/album/`
 *  segment (extra segments reject), the literal `album` slug rejected
 *  (Rust rejects bare `album` and `…/album[/]` alike), 256-char cap, and
 *  no leading/trailing/consecutive hyphens. Kept in sync with the store
 *  and mockTauri copies. */
function parseAlbumSlug(input: string): string | null {
  const path = rustTrim(input).split(/[?#]/)[0]?.replace(/\/+$/, '') ?? '';
  if (!path) return null;
  // Backend marker search is ASCII-case-insensitive (`eq_ignore_ascii_case`
  // on `/album/`): an `/ALBUM/` marker also names the slug (and an extra
  // segment after it still rejects), while the slug slice is taken from
  // the path AS SPELLED — ASCII-fold a copy only for the search.
  const afterAlbum = path.replace(/[A-Z]/g, (c) => c.toLowerCase()).indexOf('/album/');
  let tail: string;
  if (afterAlbum >= 0) {
    const after = path.slice(afterAlbum + '/album/'.length);
    if (after.includes('/')) return null;
    tail = after;
  } else if (path.includes('/')) {
    tail = path.slice(path.lastIndexOf('/') + 1);
  } else {
    tail = path;
  }
  const slug = rustTrim(tail).toLowerCase();
  if (!slug || slug === 'album') return null;
  if ([...slug].length > 256 || slug.startsWith('-') || slug.endsWith('-') || slug.includes('--')) return null;
  return /^[a-z0-9-]+$/.test(slug) ? slug : null;
}
