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
  let candidate: string;
  if (trimmed.includes('://')) {
    candidate = trimmed;
  } else if (lowered.startsWith('steamcommunity.com/') || lowered.startsWith('www.steamcommunity.com/')) {
    candidate = `https://${trimmed}`;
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

export function parseImportLink(raw: string): ImportTarget | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;

  const workshopId = parseSteamWorkshopId(trimmed);
  if (workshopId) {
    return { kind: 'steam_workshop', workshopId };
  }

  // Album matching uses the Rust trim set (backend `parse_album_slug` parity):
  // JS trim would leave a U+0085 pad around the slug/host and miss the match.
  const albumTrimmed = rustTrim(raw);
  if (!albumTrimmed) return null;

  // Anchored to the whole input: the host must be the first thing (after an
  // optional scheme/www), and the slug must run to the end (optional trailing
  // slashes, query or hash) — a longer slug or extra path segments do not match.
  // The slug segment is Rust-trimmed after the `/album/` cut and before the
  // `?#` cut (backend `parse_album_slug` parity), so Rust-whitespace padding
  // around the slug (`\u0085`, NBSP, …) does not defeat the match; the query/
  // hash tail may contain line terminators (`[\s\S]*`, not `.`).
  const albumUrlMatch = albumTrimmed.match(
    new RegExp(
      `^(?:https?:\\/\\/)?(?:www\\.)?iantruongphotography\\.com\\/album\\/${RUST_TRIM_CLASS}*([a-z0-9-]+)${RUST_TRIM_CLASS}*(?:\\/*${RUST_TRIM_CLASS}*(?:[?#][\\s\\S]*)?)$`,
      'i',
    )
  );
  if (albumUrlMatch) {
    return { kind: 'photo_album', albumSlug: rustTrim(albumUrlMatch[1]).toLowerCase() };
  }

  if (/^[a-z0-9]+(?:-[a-z0-9]+)+$/i.test(albumTrimmed)) {
    return { kind: 'photo_album', albumSlug: albumTrimmed.toLowerCase() };
  }

  return null;
}
