type ImportTarget =
  | { kind: 'steam_workshop'; workshopId: string }
  | { kind: 'photo_album'; albumSlug: string };

const STEAM_HOSTS = new Set(['steamcommunity.com', 'www.steamcommunity.com']);

const isWorkshopId = (s: string): boolean => /^\d{6,12}$/.test(s);

/**
 * Steam Workshop id from a raw id, an http(s)/scheme-less steamcommunity.com
 * filedetails link, or a steam:// CommunityFilePage/openurl URI. Mirrors the
 * backend authority (`workshop_id.rs`): hosts are matched exactly (no substring
 * hosts like `notsteamcommunity.com`), paths must be the filedetails pages, and
 * the id query value must be exactly 6–12 digits with nothing trailing it.
 */
export function parseSteamWorkshopId(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (isWorkshopId(trimmed)) return trimmed;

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
    for (const id of parsed.searchParams.getAll('id')) {
      if (isWorkshopId(id)) return id;
    }
    return null;
  }

  if (parsed.protocol === 'steam:') {
    const host = parsed.hostname.toLowerCase();
    if (host === 'url') {
      const segments = parsed.pathname.split('/').slice(1);
      if (segments[0] !== 'CommunityFilePage') return null;
      const id = segments[1] ?? '';
      if (segments.slice(2).some((seg) => seg !== '')) return null;
      return isWorkshopId(id) ? id : null;
    }
    if (host === 'openurl') {
      const prefix = 'steam://openurl/';
      if (!lowered.startsWith(prefix)) return null;
      const rest = candidate.slice(prefix.length);
      if (rest.toLowerCase().startsWith('steam://')) return null;
      return parseSteamWorkshopId(rest);
    }
    return null;
  }

  return null;
}

export function parseImportLink(raw: string): ImportTarget | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;

  const workshopId = parseSteamWorkshopId(trimmed);
  if (workshopId) {
    return { kind: 'steam_workshop', workshopId };
  }

  // Anchored to the whole input: the host must be the first thing (after an
  // optional scheme/www), and the slug must run to the end (optional trailing
  // slashes, query or hash) — a longer slug or extra path segments do not match.
  const albumUrlMatch = trimmed.match(
    /^(?:https?:\/\/)?(?:www\.)?iantruongphotography\.com\/album\/([a-z0-9-]+)(?:\/*(?:[?#].*)?)$/i
  );
  if (albumUrlMatch) {
    return { kind: 'photo_album', albumSlug: albumUrlMatch[1].toLowerCase() };
  }

  if (/^[a-z0-9]+(?:-[a-z0-9]+)+$/i.test(trimmed)) {
    return { kind: 'photo_album', albumSlug: trimmed.toLowerCase() };
  }

  return null;
}
