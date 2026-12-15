// src/dev/mockTauri.ts
// Browser-preview mock. Activates automatically when the UI is
// opened at http://localhost:1420 without the Tauri shell and implements every
// command with in-memory sample data so the whole studio is interactive.
import { clearMocks, mockConvertFileSrc, mockIPC, mockWindows } from '@tauri-apps/api/mocks';
import { parseSteamWorkshopId } from '../lib/importLinks';
import type {
  AppSettings,
  FilterMode,
  IpcCommand,
  MonitorInfo,
  PhotoItem,
  PhotoStatus,
  Playlist,
  ProjectJsonSchema,
  PublicCatalogAlbum,
  SavedAlbum,
  TransitionType,
  UniversalAdjustments,
  WallpaperItem,
  WallpaperPreset,
  WallpaperSource,
  WorkshopPreview,
  WorkshopBrowseQuery,
  BackupImportSummary,
} from '../types/ipc';

/** Commands added after the registry; kept in one block so the registry list stays untouched. */
type ExtraCommand = 'library_set_favorite' | 'playlist_delete' | 'backup_export' | 'backup_import' | 'photo_retry_now';

type Args = Record<string, unknown>;
type Emitter = (event: string, payload: unknown) => void;

const MB = 1024 * 1024;

/** Deep clone for every live return/payload leaving the mock: callers (and
 *  event listeners) must never alias — and mutate — the mock's stored rows
 *  through a returned object/array. `structuredClone` first; on failure
 *  (uncloneable test-double payloads carrying functions) a manual recursive
 *  clone of arrays/plain objects, leaving primitives/functions as-is and
 *  preserving cycles/shared references. */
function safeClone<T>(value: T): T {
  try { return structuredClone(value); } catch { /* manual fallback below */ }
  const cloneValue = (input: unknown, seen: Map<object, unknown>): unknown => {
    if (!input || typeof input !== 'object') return input;
    if (seen.has(input)) return seen.get(input);
    if (Array.isArray(input)) {
      const out: unknown[] = [];
      seen.set(input, out);
      for (const item of input) out.push(cloneValue(item, seen));
      return out;
    }
    const proto: unknown = Object.getPrototypeOf(input);
    if (proto !== Object.prototype && proto !== null) return input;
    const out: Record<string, unknown> = {};
    seen.set(input, out);
    for (const [key, entryValue] of Object.entries(input as Record<string, unknown>)) {
      Object.defineProperty(out, key, {
        value: cloneValue(entryValue, seen), enumerable: true, writable: true, configurable: true,
      });
    }
    return out;
  };
  try { return cloneValue(value, new Map()) as T; } catch { return value; }
}

/** Compare by Unicode code points (one string per code point when spread),
 *  matching Rust `String`/`BTreeMap` raw-key ordering — NOT UTF-16 units. */
function compareCodePoints(a: string, b: string): number {
  const aa = [...a];
  const bb = [...b];
  const n = Math.min(aa.length, bb.length);
  for (let i = 0; i < n; i += 1) {
    const diff = (aa[i].codePointAt(0) ?? 0) - (bb[i].codePointAt(0) ?? 0);
    if (diff !== 0) return diff;
  }
  return aa.length - bb.length;
}

/** f32 rounding boundary for settings sanitization: a finite double strictly below
 *  `f32::MAX + 0.5 ULP` (ULP at the top binade is 2^104) rounds to a finite f32 in
 *  Rust and clamps; at/above it rounds to non-finite f32 and falls back. */
const F32_MAX_ROUNDING_BOUNDARY = 3.4028234663852886e38 + 2 ** 103;

/** Rust `str::trim` / `char::is_whitespace` set (Unicode White_Space): includes
 *  U+0085 (NEL) and excludes U+FEFF — the reverse of JS `trim()` on those two.
 *  Slug, username, preset-name and property-key trimming must mirror Rust. */
const RUST_WHITESPACE = '[\u0009-\u000d\u0020\u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]';
function rustTrim(value: string): string {
  return value
    .replace(new RegExp(`^${RUST_WHITESPACE}+`), '')
    .replace(new RegExp(`${RUST_WHITESPACE}+$`), '');
}
function isRustWhitespace(char: string): boolean {
  return new RegExp(`^${RUST_WHITESPACE}$`).test(char);
}

const SHA256_K = [
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/** Rust `import_hash128` (local_import.rs): the first 16 bytes of SHA-256
 *  over the canonical source path, hex-encoded (32 lowercase hex chars).
 *  The mock has no real filesystem to canonicalize, so the given path
 *  string stands in for the canonical one — the identity is distinct per
 *  source path and stable for the same path, exactly like the backend. */
function importHash128(text: string): string {
  const msg = new TextEncoder().encode(text);
  const bitLen = msg.length * 8;
  const paddedLen = Math.ceil((msg.length + 9) / 64) * 64;
  const buf = new Uint8Array(paddedLen);
  buf.set(msg);
  buf[msg.length] = 0x80;
  const dv = new DataView(buf.buffer);
  dv.setUint32(paddedLen - 4, bitLen >>> 0);
  dv.setUint32(paddedLen - 8, Math.floor(bitLen / 2 ** 32));
  const H = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
  const w = new Uint32Array(64);
  const rotr = (x: number, n: number): number => (x >>> n) | (x << (32 - n));
  for (let off = 0; off < paddedLen; off += 64) {
    for (let i = 0; i < 16; i += 1) w[i] = dv.getUint32(off + i * 4);
    for (let i = 16; i < 64; i += 1) {
      const s0 = rotr(w[i - 15], 7) ^ rotr(w[i - 15], 18) ^ (w[i - 15] >>> 3);
      const s1 = rotr(w[i - 2], 17) ^ rotr(w[i - 2], 19) ^ (w[i - 2] >>> 10);
      w[i] = (w[i - 16] + s0 + w[i - 7] + s1) >>> 0;
    }
    let [a, b, c, d, e, f, g, h] = H;
    for (let i = 0; i < 64; i += 1) {
      const S1 = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25);
      const ch = (e & f) ^ (~e & g);
      const t1 = (h + S1 + ch + SHA256_K[i] + w[i]) >>> 0;
      const S0 = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22);
      const maj = (a & b) ^ (a & c) ^ (b & c);
      const t2 = (S0 + maj) >>> 0;
      h = g; g = f; f = e; e = (d + t1) >>> 0; d = c; c = b; b = a; a = (t1 + t2) >>> 0;
    }
    H[0] = (H[0] + a) >>> 0; H[1] = (H[1] + b) >>> 0; H[2] = (H[2] + c) >>> 0; H[3] = (H[3] + d) >>> 0;
    H[4] = (H[4] + e) >>> 0; H[5] = (H[5] + f) >>> 0; H[6] = (H[6] + g) >>> 0; H[7] = (H[7] + h) >>> 0;
  }
  return H.map((x) => x.toString(16).padStart(8, '0')).join('').slice(0, 32);
}

/** Lexical stand-in for Rust `Path::canonicalize` (which `import_local`
 *  hashes): the mock has no filesystem, so `.`/`..` segments, duplicate
 *  separators and trailing separators are resolved lexically and both
 *  `/` and `\` count as separators, with a Windows drive prefix kept.
 *  Symlink resolution cannot be mirrored without a real filesystem —
 *  documented divergence — but spelling variants of one path
 *  (`/a/b/`, `/a//b`, `/a/x/../b`) hash identically, exactly like the
 *  canonicalized backend identity. */
function canonicalMockPathForHash(path: string): string {
  const unified = path.replace(/\\/g, '/');
  const drive = /^[A-Za-z]:\//.test(unified) ? unified.slice(0, 2) : '';
  const rest = drive ? unified.slice(2) : unified;
  const absolute = rest.startsWith('/') || !!drive;
  const parts: string[] = [];
  for (const seg of rest.split('/')) {
    if (seg === '' || seg === '.') continue;
    if (seg === '..') {
      if (parts.length > 0 && parts[parts.length - 1] !== '..') parts.pop();
      else if (!absolute) parts.push('..');
      continue;
    }
    parts.push(seg);
  }
  const joined = parts.join('/');
  if (drive) return joined ? `${drive}/${joined}` : `${drive}/`;
  if (absolute) return joined ? `/${joined}` : '/';
  return joined || '.';
}

/** JSON wire semantics for a plain-object command argument: only OWN
 *  enumerable properties ever reach the backend, and function/symbol (and
 *  undefined) values are dropped by serialization instead of failing type
 *  checks. Snapshot through `Object.entries` (own keys, each getter read
 *  once) dropping those values, so nested readers below see exactly what
 *  the wire would carry — inherited prototype members never existed. */
function jsonObjectSnapshot(value: Record<string, unknown>): Record<string, unknown> {
  return Object.fromEntries(
    Object.entries(value).filter(([, v]) => v !== undefined && typeof v !== 'function' && typeof v !== 'symbol'),
  );
}

/** An `Option<T>` argument field under JSON wire semantics: a function or
 *  symbol value is DROPPED by serialization, so the backend sees the field
 *  as absent (None) — never a wrong-typed present value to reject. */
function optionArgValue(value: unknown): unknown {
  return typeof value === 'function' || typeof value === 'symbol' ? undefined : value;
}

/** Serde externally-tagged UNIT enum (`FilterMode`, `PlaylistMode`,
 *  `IpcFitMode`, `WorkshopSort`, `WorkshopDownloadSource`): the wire forms
 *  are the bare variant string (`"all"`) and the single-key map form with
 *  unit content (`{"all": null}`) — verified against serde_json, which
 *  rejects any other content (`[]`, `{}`, numbers, strings), multi-key or
 *  empty maps, seq forms like `["all"]`, and unknown variants. Entries are
 *  own-enumerable only, with JSON-drop semantics for the content (a
 *  function/symbol/undefined content drops the entry, leaving an empty map
 *  that rejects). Returns the variant spelling, or null to reject. */
function unitEnumVariant(value: unknown, variants: readonly string[]): string | null {
  if (typeof value === 'string') return variants.includes(value) ? value : null;
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null;
  const entries = Object.entries(value as Record<string, unknown>)
    .filter(([, v]) => v !== undefined && typeof v !== 'function' && typeof v !== 'symbol');
  if (entries.length !== 1) return null;
  const [[variant, content]] = entries;
  return variants.includes(variant) && content === null ? variant : null;
}

/** XML-escape text interpolated into the SVG markup (`&` first, then the
 *  markup/quote breakouts `<`, `>`, `"`), so a hostile label can never
 *  break out of its `<text>` element or forge attributes/markup. */
function escapeXmlText(value: string): string {
  return value
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}

/** Inline SVG gradient thumbnails so the preview works fully offline. */
function svgThumb(a: string, b: string, label: string, w = 640, h = 400): string {
  const svg =
    `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}">` +
    `<defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="${a}"/>` +
    `<stop offset="1" stop-color="${b}"/></linearGradient></defs>` +
    `<rect width="100%" height="100%" fill="url(#g)"/>` +
    `<circle cx="${w * 0.72}" cy="${h * 0.3}" r="${h * 0.16}" fill="rgba(255,255,255,0.35)"/>` +
    `<path d="M0 ${h * 0.78} L${w * 0.3} ${h * 0.45} L${w * 0.55} ${h * 0.7} L${w * 0.78} ${h * 0.5} L${w} ${h * 0.75} L${w} ${h} L0 ${h} Z" fill="rgba(9,11,18,0.55)"/>` +
    `<text x="24" y="${h - 24}" font-family="sans-serif" font-size="22" fill="rgba(255,255,255,0.85)">${escapeXmlText(label)}</text>` +
    `</svg>`;
  // Strip lone surrogates (code-point-wise): a split surrogate pair in any
  // interpolated part (e.g. a stem sliced by UTF-16 units by a caller)
  // would make `encodeURIComponent` throw URIError — drop only the lone
  // halves, keep every paired astral code point intact.
  const safeSvg = [...svg].filter((ch) => {
    const cp = ch.codePointAt(0) ?? 0;
    return cp < 0xd800 || cp > 0xdfff;
  }).join('');
  return `data:image/svg+xml;charset=utf-8,${encodeURIComponent(safeSvg)}`;
}

const DEFAULT_ADJUSTMENTS: UniversalAdjustments = {
  volume: 1.0,
  muted: false,
  audioSensitivity: 1.0,
  playbackSpeed: 1.0,
  fitMode: 'fill',
  zoom: 1.0,
  offsetX: 0,
  offsetY: 0,
  brightness: 0,
  contrast: 1,
  saturation: 1,
  hueShift: 0,
};

const PHOTO_PALETTE: Array<[string, string, string]> = [
  ['#f97316', '#7c3aed', 'bald-mountain-11-1'],
  ['#0ea5e9', '#1e3a8a', 'cape-horn-11-7'],
  ['#22c55e', '#0f172a', 'mt-rainier-astro'],
  ['#eab308', '#be123c', 'seattle-street-night'],
  ['#38bdf8', '#312e81', 'bald-mountain-11-1'],
  ['#f43f5e', '#1e1b4b', 'husky-stadium-sports'],
];

/** Builds a pseudo QR-code matrix with the three finder patterns. */
export function buildDemoQrMatrix(size = 29, seed = 7): boolean[][] {
  let s = seed;
  const rand = () => {
    s = (s * 1103515245 + 12345) & 0x7fffffff;
    return s / 0x7fffffff;
  };
  const m = Array.from({ length: size }, () => Array.from({ length: size }, () => rand() > 0.55));
  const finder = (r0: number, c0: number) => {
    for (let r = -1; r <= 7; r++) {
      for (let c = -1; c <= 7; c++) {
        const rr = r0 + r;
        const cc = c0 + c;
        if (rr < 0 || cc < 0 || rr >= size || cc >= size) continue;
        const ring = Math.max(Math.abs(r - 3), Math.abs(c - 3));
        m[rr][cc] = r >= 0 && r <= 6 && c >= 0 && c <= 6 && ring !== 2 && ring !== 4;
      }
    }
  };
  finder(0, 0);
  finder(0, size - 7);
  finder(size - 7, 0);
  return m;
}

function sceneProject(): ProjectJsonSchema {
  return {
    title: 'Neon Rain City',
    type: 'scene',
    file: 'scene.json',
    preview: 'preview.gif',
    description: 'Rainy cyberpunk skyline with audio-reactive neon signs.',
    tags: ['Scene', 'Cyberpunk', 'Audio Responsive'],
    workshopid: '2841928371',
    general: {
      supportsaudioprocessing: true,
      localization: {
        'en-us': {
          ui_browse_properties_scheme_color: 'Scheme Color',
          ui_browse_properties_weather: 'Weather',
          ui_browse_properties_rain_speed: 'Rain Speed',
          ui_weather_clear: 'Clear',
          ui_weather_rain: 'Rain',
          ui_weather_storm: 'Storm',
        },
      },
      properties: {
        group_weather: { type: 'group', text: '<b>Weather</b>', order: 0 },
        weather_mode: {
          type: 'combo',
          text: 'ui_browse_properties_weather',
          order: 1,
          value: 1,
          options: [
            { label: 'ui_weather_clear', value: 0 },
            { label: 'ui_weather_rain', value: 1 },
            { label: 'ui_weather_storm', value: 2 },
          ],
        },
        enable_rain: { type: 'bool', text: 'Enable Rain', order: 2, value: true },
        rain_speed: {
          type: 'slider',
          text: 'ui_browse_properties_rain_speed',
          order: 3,
          min: 0,
          max: 2,
          fraction: true,
          value: 1.2,
          condition: 'enable_rain.value == true && weather_mode.value != 0',
        },
        group_look: { type: 'group', text: 'Look', order: 10 },
        schemecolor: { type: 'color', text: 'ui_browse_properties_scheme_color', order: 11, value: '0.14902 0.45098 0.85098' },
        show_clock: { type: 'bool', text: 'Show Clock', order: 12, value: true },
        clock_label: { type: 'text', text: 'Clock Caption', order: 13, value: 'Seattle', condition: 'show_clock.value' },
        custom_logo: { type: 'file', text: 'Custom Logo', order: 14, value: '' },
      },
    },
  };
}

function initialWallpapers(): WallpaperItem[] {
  const scene = sceneProject();
  return [
    {
      wallpaperId: 'workshop:2841928371',
      workshopId: '2841928371',
      title: scene.title ?? 'Neon Rain City',
      type: 'scene',
      previewPath: svgThumb('#7c3aed', '#0ea5e9', 'Neon Rain City'),
      installDir: '/Users/demo/Library/Application Support/Steam/steamapps/workshop/content/431960/2841928371',
      bytes: 160 * MB,
      audioReactive: true,
      windowsOnly: false,
      projectJson: scene,
      userProperties: { weather_mode: 1, enable_rain: true, rain_speed: 1.2, schemecolor: '0.14902 0.45098 0.85098', show_clock: true, clock_label: 'Seattle' },
      adjustments: { ...DEFAULT_ADJUSTMENTS },
      isFavorite: false,
    },
    {
      wallpaperId: 'workshop:1966389027',
      workshopId: '1966389027',
      title: 'Lo-fi Train Window',
      type: 'video',
      previewPath: svgThumb('#f59e0b', '#9d174d', 'Lo-fi Train Window'),
      installDir: '/mock/TruongPaper/workshop/1966389027',
      bytes: 84 * MB,
      audioReactive: false,
      windowsOnly: false,
      projectJson: { title: 'Lo-fi Train Window', type: 'video', file: 'train.mp4', tags: ['Video', 'Relaxing'], general: { properties: {} } },
      userProperties: {},
      adjustments: { ...DEFAULT_ADJUSTMENTS, volume: 0.3 },
      isFavorite: false,
    },
    {
      wallpaperId: 'workshop:2504133121',
      workshopId: '2504133121',
      title: 'Audio Orb Visualizer',
      type: 'web',
      previewPath: svgThumb('#22d3ee', '#4c1d95', 'Audio Orb'),
      installDir: '/mock/TruongPaper/workshop/2504133121',
      bytes: 12 * MB,
      audioReactive: true,
      windowsOnly: false,
      projectJson: {
        title: 'Audio Orb Visualizer',
        type: 'web',
        file: 'index.html',
        tags: ['Web', 'Audio Responsive'],
        general: {
          supportsaudioprocessing: true,
          properties: {
            orb_size: { type: 'slider', text: 'Orb Size', min: 10, max: 100, value: 55, order: 1 },
            orb_color: { type: 'color', text: 'Orb Color', value: '0.2 0.8 1.0', order: 2 },
          },
        },
      },
      userProperties: { orb_size: 55, orb_color: '0.2 0.8 1.0' },
      adjustments: { ...DEFAULT_ADJUSTMENTS },
      isFavorite: false,
    },
    {
      wallpaperId: 'workshop:1100550912',
      workshopId: '1100550912',
      title: 'Desktop Aquarium (EXE)',
      type: 'application',
      previewPath: svgThumb('#14b8a6', '#082f49', 'Desktop Aquarium'),
      installDir: '/mock/TruongPaper/workshop/1100550912',
      bytes: 210 * MB,
      audioReactive: false,
      windowsOnly: true,
      projectJson: { title: 'Desktop Aquarium (EXE)', type: 'application', file: 'aquarium.exe', tags: ['Application'], general: { properties: {} } },
      userProperties: {},
      adjustments: { ...DEFAULT_ADJUSTMENTS },
      isFavorite: false,
    },
  ];
}

export interface MockBackend {
  handle: (cmd: string, args?: Args) => unknown;
  /** Snapshot accessors for tests. */
  state: () => {
    photoStatus: PhotoStatus;
    savedAlbums: SavedAlbum[];
    wallpapers: WallpaperItem[];
    monitors: MonitorInfo[];
    playlists: Playlist[];
    settings: AppSettings;
  };
}

/**
 * Pure in-memory implementation of every command. `emitEvent` receives the
 * Rust → frontend events the real backend would send; `schedule` controls timing
 * of simulated async work (download progress, QR codes).
 */
export function createMockBackend(
  emitEvent: Emitter = () => {},
  schedule: (fn: () => void, ms: number) => void = (fn, ms) => void setTimeout(fn, ms)
): MockBackend {
  let photoSeq = 0;
  /** Monotonic id counter (Rust `db::new_id`: `{prefix}-{now_ms}-{counter}`
   *  with a process-static counter). A session counter suffices for preview
   *  parity — crucially it never shrinks/reuses when a preset/playlist is
   *  deleted, so delete+recreate in the same millisecond cannot resurrect a
   *  live id (which `playlist_save`'s upsert / preset matching would hit). */
  let mockIdSeq = 0;
  const newMockId = (prefix: string): string => `${prefix}-${Date.now()}-${mockIdSeq++}`;
  /** Every photo id ever created here (the backend cache row survives eviction, so a
   *  favorited-evicted id is "known but not downloaded", unlike a never-seen id). */
  const knownPhotoIds = new Set<string>();
  const makePhoto = (overrides: Partial<PhotoItem> = {}): PhotoItem => {
    const [a, b, slug] = PHOTO_PALETTE[photoSeq % PHOTO_PALETTE.length];
    const portrait = photoSeq % 4 === 3;
    photoSeq += 1;
    const id = `demo-photo-${photoSeq.toString().padStart(4, '0')}`;
    knownPhotoIds.add(id);
    return {
      id,
      albumSlug: slug,
      albumUrl: `https://iantruongphotography.com/album/${slug}`,
      filePath: svgThumb(a, b, slug, portrait ? 400 : 640, portrait ? 640 : 400),
      width: portrait ? 4000 : 6000,
      height: portrait ? 6000 : 4000,
      bytes: Math.round((12 + (photoSeq % 7) * 1.4) * MB),
      featured: photoSeq % 2 === 1,
      isFavorite: false,
      downloadedAt: Date.now() - Math.max(0, 10 - photoSeq) * 60_000,
      lastShownAt: null,
      ...overrides,
    };
  };

  let settings: AppSettings = {
    rotationIntervalSeconds: 1800,
    transitionType: 'liquid_glass',
    transitionDurationSeconds: 1.2,
    skipMismatchedOrientation: true,
    defaultFitMode: 'fill',
    exhaustionAutoReset: true,
    maxPhotoCacheBytes: 2048 * MB,
    fpsCap: 60,
    qualityPreset: 'high',
    pauseOnFullscreen: true,
    pauseOnMaximized: false,
    batteryPolicy: 'pause_animations',
    launchAtLogin: true,
    syncLockScreen: false,
    multiMonitorMode: 'independent',
    nextHotkey: 'CmdOrCtrl+Alt+Right',
    pauseHotkey: 'CmdOrCtrl+Alt+P',
    renderGpu: 'auto',
    adjustWindowsColor: true,
    photoDownloadsPerDay: 48,
    photoShowTime: false,
    photoShowAlbum: false,
    photoShowExif: false,
    photoCaptionByMonitor: {},
    photoSchemeColor: '',
  };

  const current1 = makePhoto({ isFavorite: true, lastShownAt: Date.now() - 300_000 });
  const current2 = makePhoto({ lastShownAt: Date.now() - 200_000 });
  const favorites = new Map([[current1.id, current1]]);
  /** Previously-shown cached photos rotated away from a display (backend
   *  `PreviouslyShown` pool): still on disk, so rotation can fall back to them
   *  and they can still be favorited, until evicted/cleared/blacklisted. */
  const shownPool = new Map<string, PhotoItem>();
  // DISPLAY-2's seeded source is a workshop wallpaper (see `monitors`
  // below): Rust `set_monitor_source` clears that display's current photo
  // when a non-Photo source is set, so a current photo there is unreachable
  // backend state. The photo it showed before the switch sits in the
  // previously-shown pool instead, and DISPLAY-2's current is null.
  shownPool.set(current2.id, current2);
  let queue: PhotoItem[] = Array.from({ length: 5 }, () => makePhoto());
  let currentByMonitor: Record<string, PhotoItem | null> = { 'DISPLAY-1': current1, 'DISPLAY-2': null };
  /** Own-property read of the current photo for a monitor: absent reads
   *  `null`, NEVER an inherited member (`__proto__`/`constructor`/`toString`
   *  on `Object.prototype`) — an inherited function/object would be
   *  "remembered" into `shownPool` under an undefined id. */
  const currentPhotoForMonitor = (monitorId: string): PhotoItem | null =>
    (Object.hasOwn(currentByMonitor, monitorId) ? currentByMonitor[monitorId] : null) ?? null;
  let filterMode: FilterMode = 'featured';
  let featuredOnly = true;
  // Shown-photo history per album (the backend resets it per album or all at once).
  const historyByAlbum = new Map<string, number>([
    ['bald-mountain-11-1', 3],
    ['cape-horn-11-7', 3],
    ['seattle-street-night', 3],
    ['husky-stadium-sports', 3],
    ['mt-rainier-astro', 2],
  ]);
  const totalHistory = () => [...historyByAlbum.values()].reduce((sum, n) => sum + n, 0);
  /** Distinct photo ids currently counted in history (backend `photos_history`
   *  is keyed by photo_id with an upsert: showing the same photo again updates
   *  its row, it does not add a second one). The seeded shown photos (the
   *  on-screen DISPLAY-1 photo and DISPLAY-2's previously-shown photo) are
   *  part of the seeded per-album counts above; every later first show adds
   *  its id. */
  const historyPhotoIds = new Map<string, string>([
    [current1.id, current1.albumSlug],
    [current2.id, current2.albumSlug],
  ]);
  const recordShownInHistory = (photo: PhotoItem) => {
    if (historyPhotoIds.has(photo.id)) return;
    historyPhotoIds.set(photo.id, photo.albumSlug);
    historyByAlbum.set(photo.albumSlug, (historyByAlbum.get(photo.albumSlug) ?? 0) + 1);
  };
  /** Distinct blacklisted photo ids (the backend count is a row count with
   *  ON CONFLICT DO NOTHING, so blacklisting the same photo twice counts once). */
  const blacklistedIds = new Set<string>();
  /** Set once `runtime_shutdown_for_update`/`restart_app_after_update` runs (the
   *  backend's `UPDATER_SHUTDOWN_REQUESTED`, never cleared): gated commands refuse
   *  with `ensure_not_updater_shutdown` parity from then on. */
  let updaterShutdownRequested = false;
  const ensureNotUpdaterShutdown = (): void => {
    if (updaterShutdownRequested) {
      throw new Error('TruongPaper is shutting down to install an update; please try again after it restarts');
    }
  };
  /** Steam admission after shutdown (Rust `steam.rs` `refused()`): the
   *  sidecar task-slot admission refuses new Steam work with exactly
   *  "Steam session is shutting down" — NOT the updater-shutdown text the
   *  gated non-Steam commands above use. */
  const ensureSteamSessionNotShuttingDown = (): void => {
    if (updaterShutdownRequested) {
      throw new Error('Steam session is shutting down');
    }
  };
  let isRefilling = false;
  /** Backend `SlidingRateLimiter` ceiling/window parity: at most 90
   *  requests per 300-second window (the Rust safe ceiling under the
   *  100-request hard cap) — never seed above it. The Rust limiter keeps
   *  one timestamp per request and prunes only those OLDER than the
   *  window (`now - ts > window`), so the budget replenishes request by
   *  request as timestamps age out — NOT in fixed epoch buckets (a bucket
   *  rollover would instantly refill a just-spent budget at a boundary).
   *  `remaining = 90 - count(ts within 300s)`, recomputed from the current
   *  (virtual) clock on every read. Refill stops consuming at zero, like
   *  the Rust `can_make_request` gate. */
  const RATE_LIMIT_MAX_REQUESTS = 90;
  const RATE_LIMIT_WINDOW_MS = 300_000;
  let rateLimitTimestamps: number[] = [];
  const pruneRateLimitTimestamps = (now: number): void => {
    rateLimitTimestamps = rateLimitTimestamps.filter((ts) => now - ts <= RATE_LIMIT_WINDOW_MS);
  };
  const rateLimitRemainingNow = (): number => {
    pruneRateLimitTimestamps(Date.now());
    return Math.max(0, RATE_LIMIT_MAX_REQUESTS - rateLimitTimestamps.length);
  };
  /** Budget gate for a new request: refuses (without recording) at zero. */
  const rateLimitBudgetAvailable = (): boolean => rateLimitRemainingNow() > 0;
  /** Record one successful request against the sliding window. */
  const recordRateLimitRequest = (): void => {
    const now = Date.now();
    pruneRateLimitTimestamps(now);
    rateLimitTimestamps.push(now);
  };
  /** Assert budget for a command the backend runs through the limiter:
   *  rejects at zero (recording nothing) with the caller's message — the
   *  `photo_add_album` budget text by default, the PhotoApiError catalog
   *  text (`rate limited by server (HTTP 429)`) for the catalog walk,
   *  mirroring which Rust error each path surfaces. */
  const assertRateLimitBudget = (message = 'Photo API request budget reached; try again in a few minutes'): void => {
    if (!rateLimitBudgetAvailable()) {
      throw new Error(message);
    }
  };
  // Seeded cached bytes are exactly the bytes of the photos present at
  // seed (distinct ids across the on-screen, queued, favorited and
  // previously-shown pools — ~113.4 MB for the seven seeded photos), so
  // eviction/accounting math starts from the same total the status reports.
  let cachedBytes = [...new Map(
    [current1, current2, ...queue].map((p) => [p.id, p] as const),
  ).values()].reduce((sum, p) => sum + p.bytes, 0);
  let downloadsToday = 0;
  /** Local-day bucket for `downloadsToday` (backend daily budget resets at
   *  local midnight): the stamp is recomputed from the current local date
   *  on every read/increment and the counter resets when the day changes,
   *  instead of accumulating forever for the backend's lifetime. */
  const localDayStamp = (): string => {
    const now = new Date(Date.now());
    return `${now.getFullYear()}-${now.getMonth() + 1}-${now.getDate()}`;
  };
  let downloadsTodayDay = localDayStamp();
  const rollDownloadsToday = (): void => {
    const today = localDayStamp();
    if (today !== downloadsTodayDay) {
      downloadsTodayDay = today;
      downloadsToday = 0;
    }
  };

  const catalog: PublicCatalogAlbum[] = [
    ['bald-mountain-11-1', 'Bald Mountain 11/1', 'Landscape', 41, '#f97316', '#7c3aed'],
    ['cape-horn-11-7', 'Cape Horn 11/7', 'Landscape', 1, '#0ea5e9', '#1e3a8a'],
    ['seattle-street-night', 'Seattle Street Night', 'Street', 27, '#eab308', '#be123c'],
    ['husky-stadium-sports', 'Husky Stadium', 'Sports', 64, '#f43f5e', '#1e1b4b'],
    ['mt-rainier-astro', 'Mt. Rainier Milky Way', 'Astro', 18, '#22c55e', '#0f172a'],
  ].map(([slug, title, category, count, a, b], i) => ({
    albumId: `demo-album-${i + 1}`,
    type: 'photo' as const,
    title: String(title),
    description: `${title} — public album on iantruongphotography.com`,
    category: String(category),
    imageCount: Number(count),
    coverImageUrl: svgThumb(String(a), String(b), String(title), 1280, 800),
    coverThumbnailUrl: svgThumb(String(a), String(b), String(title)),
    coverBlurhash: 'LGF5]+Yk^6#M@-5c,1J5@[or[Q6.',
    slug: String(slug),
  }));

  let savedAlbums: SavedAlbum[] = [
    {
      albumSlug: 'bald-mountain-11-1',
      displayName: 'Bald Mountain 11/1',
      albumUrl: 'https://iantruongphotography.com/album/bald-mountain-11-1',
      isEnabled: true,
      coverThumbnailUrl: catalog[0].coverThumbnailUrl,
      imageCount: 41,
      addedAt: Date.now() - 86400_000,
    },
  ];

  let wallpapers = initialWallpapers();
  /** Backend `UniversalAdjustments::from_stored_json` parity: wallpapers the
   *  backend inserts store `'{}'` adjustments (no `fitMode`), so at READ time a
   *  missing/invalid stored `fitMode` is filled from the CURRENT
   *  `settings.defaultFitMode` — never frozen at creation. Seeded/downloaded/
   *  imported wallpapers are "unset" here; an explicit adjustments write or a
   *  preset apply stores a real `fitMode` and clears the flag. */
  const fitModeUnsetWallpaperIds = new Set<string>(wallpapers.map((w) => w.wallpaperId));
  const FIT_MODES: ReadonlyArray<UniversalAdjustments['fitMode']> = ['fill', 'fit_blur', 'fit_black', 'stretch'];
  const currentDefaultFitMode = (): UniversalAdjustments['fitMode'] =>
    (FIT_MODES as ReadonlyArray<string>).includes(settings.defaultFitMode)
      ? settings.defaultFitMode as UniversalAdjustments['fitMode']
      : 'fill';
  const resolveWallpaperForRead = (w: WallpaperItem): WallpaperItem => {
    const stored = w.adjustments?.fitMode as string | undefined;
    const fitMode = !fitModeUnsetWallpaperIds.has(w.wallpaperId) && stored !== undefined
      && FIT_MODES.includes(stored as UniversalAdjustments['fitMode'])
      ? stored as UniversalAdjustments['fitMode']
      : currentDefaultFitMode();
    const resolved = fitMode === stored ? w : { ...w, adjustments: { ...w.adjustments, fitMode } };
    // IPC-style copy: callers must never alias (and mutate) the stored row
    // through a read result (safe-clone fallback for uncloneable payloads).
    return safeClone(resolved);
  };
  /** SQLite `COLLATE NOCASE` ordering (db.rs list queries): case folding is
   *  ASCII-only (A–Z), then everything compares by UTF-8 byte order (SQLite
   *  TEXT ordering is `memcmp` on the UTF-8 bytes — JS `<` is UTF-16 code-unit
   *  order, which flips astral characters against U+E000+ BMP characters);
   *  ties fall to the id column's BINARY (UTF-8 byte) order. Mirrors
   *  `ORDER BY title COLLATE NOCASE, wallpaper_id` / `ORDER BY name COLLATE
   *  NOCASE, playlist_id` on every read, instead of insertion order. */
  const utf8Encoder = new TextEncoder();
  const compareUtf8Bytes = (a: string, b: string): number => {
    const aa = utf8Encoder.encode(a);
    const bb = utf8Encoder.encode(b);
    const n = Math.min(aa.length, bb.length);
    for (let i = 0; i < n; i += 1) {
      if (aa[i] !== bb[i]) return aa[i] - bb[i];
    }
    return aa.length - bb.length;
  };
  const compareNoCase = (a: string, b: string): number => {
    const aa = a.replace(/[A-Z]/g, (c) => c.toLowerCase());
    const bb = b.replace(/[A-Z]/g, (c) => c.toLowerCase());
    return compareUtf8Bytes(aa, bb);
  };
  /** Rust `eq_ignore_ascii_case`: ASCII A–Z folding ONLY (never JS
   *  `toLowerCase()`, which also folds non-ASCII code points). */
  const eqIgnoreAsciiCase = (a: string, b: string): boolean =>
    a.replace(/[A-Z]/g, (c) => c.toLowerCase()) === b.replace(/[A-Z]/g, (c) => c.toLowerCase());
  const compareIds = (a: string, b: string): number => compareUtf8Bytes(a, b);
  const compareWallpapersForRead = (a: WallpaperItem, b: WallpaperItem): number =>
    compareNoCase(a.title ?? '', b.title ?? '') || compareIds(a.wallpaperId ?? '', b.wallpaperId ?? '');
  const comparePlaylistsForRead = (a: Playlist, b: Playlist): number =>
    compareNoCase(a.name ?? '', b.name ?? '') || compareIds(a.playlistId ?? '', b.playlistId ?? '');
  const wallpapersForRead = (): WallpaperItem[] => wallpapers.map(resolveWallpaperForRead).sort(compareWallpapersForRead);
  /** Backend trust storage: the FULL fingerprint recorded by
   *  `application_set_trusted`, keyed by the raw wallpaper id. Trust is
   *  never a bare boolean: `application_is_trusted`, playlist playability
   *  and the spawn path in `monitor_apply_wallpaper` all RE-VERIFY by
   *  recomputing the current fingerprint and comparing — an executable
   *  (or companion set) that changed since consent reads as untrusted at
   *  every gate, exactly like the Rust spawn re-hash. */
  const trustedApplications = new Map<string, string>();
  /** Deterministic 64-char hex stand-in for the backend sha256 fingerprint, stable
   *  per wallpaper id (the mock has no executable bytes to hash). */
  const mockFingerprint = (wallpaperId: string): string => {
    let out = '';
    let seed = 2166136261;
    while (out.length < 64) {
      for (let i = 0; i < wallpaperId.length; i += 1) {
        seed ^= wallpaperId.charCodeAt(i);
        seed = Math.imul(seed, 16777619) >>> 0;
      }
      out += seed.toString(16).padStart(8, '0');
    }
    return out.slice(0, 64);
  };
  /** The mock's full application fingerprint for a wallpaper object:
   *  canonical exe path + companion segment + exe sha256 segment — never
   *  the bare exe hex alone, so consent binds to the path and companions
   *  the user reviewed. The mock has no files to enumerate, so the
   *  companion segment is empty (any forged `lib:` entry — magic-named,
   *  ADS-styled (`name.dll:stream`) or otherwise — fails the exact
   *  full-fingerprint comparison at trust/spawn time, mirroring the Rust
   *  re-hash rejecting a fingerprint whose companion segment does not
   *  match the folder's current listing). */
  const fullMockFingerprint = (wallpaper: WallpaperItem): string => {
    const exePath = wallpaper.projectJson.file
      ? `${wallpaper.installDir}/${wallpaper.projectJson.file}`
      : wallpaper.installDir;
    return `${exePath}|lib:|sha256:${mockFingerprint(wallpaper.wallpaperId)}`;
  };
  /** Spawn-time trust re-verification: the stored fingerprint must equal
   *  the fingerprint recomputed from the wallpaper's CURRENT exe path. */
  const isApplicationTrustedNow = (wallpaper: WallpaperItem): boolean =>
    trustedApplications.get(wallpaper.wallpaperId) === fullMockFingerprint(wallpaper);

  /** In-flight Workshop downloads by workshop id; cancelling stops their scheduled steps.
   *  `steamSource` distinguishes the Steam-sidecar source from GGNetwork:
   *  an updater-shutdown abort of a Steam-source download surfaces as the
   *  generic error progress (`Steam task was cancelled`), while a
   *  requested cancellation (logout/cancel command, either source) fails
   *  with "Download cancelled." and reports the cancelled state. */
  const activeDownloads = new Map<string, { cancelled: boolean; steamSource: boolean }>();
  /** Wallpaper ids deleted while a download of that id was in flight (registered by
   *  `library_delete_wallpaper`): a completion landing while the id is in this set
   *  must not resurrect the deleted row (Rust refuses the commit while the folder
   *  is in the deleting set). A download STARTED after the delete clears the id —
   *  that fresh re-download may legitimately re-add it. */
  const deletingWallpaperIds = new Set<string>();
  let steamAccount: string | null = null;
  /** Rejecter for an in-flight QR sign-in (the backend rejects a cancelled/closed
   *  sign-in with "Steam sign-in was cancelled.", it does not resolve it). */
  let rejectQrLogin: ((error: Error) => void) | null = null;
  let finishSteamLogin: (() => void) | null = null;
  /** Rejecter for an in-flight credentials sign-in, so `steam_cancel_login` settles it
   *  instead of leaving its promise pending forever (the backend rejects with
   *  "Steam sign-in was cancelled."). */
  let cancelCredentialsLogin: ((error: Error) => void) | null = null;
  /** Bumped on every login start and every settle (cancel/logout), so scheduled
   *  QR/2FA/finish callbacks from a dead attempt never fire into a later one. */
  let steamLoginGeneration = 0;
  /** Reject every pending sign-in as superseded by a newer sign-in: a second
   *  login start must settle the first attempt's promise instead of
   *  overwriting its rejecter/finisher and orphaning it. The rejection text
   *  is the backend's task-cancellation text (`SIGN_IN_CANCELLED`): the
   *  newer sign-in cancelling the previous sign-in's sidecar task rejects
   *  its login that way. (The save-generation "superseded by a newer
   *  sign-in" wording is only for an attempt already past its task into
   *  `save_signed_in_account` when the generation moves.) */
  const supersedePendingSteamLogins = () => {
    const rejectQr = rejectQrLogin;
    rejectQrLogin = null;
    finishSteamLogin = null;
    const rejectCredentials = cancelCredentialsLogin;
    cancelCredentialsLogin = null;
    const superseded = () => new Error('Steam sign-in was cancelled.');
    rejectQr?.(superseded());
    rejectCredentials?.(superseded());
  };
  /** Settle every pending sign-in (QR and credentials) as cancelled, like the backend
   *  task abort behind both `steam_cancel_login` and `steam_logout`. */
  const settlePendingSteamLogins = () => {
    steamLoginGeneration += 1;
    const rejectQr = rejectQrLogin;
    rejectQrLogin = null;
    finishSteamLogin = null;
    const rejectCredentials = cancelCredentialsLogin;
    cancelCredentialsLogin = null;
    rejectQr?.(new Error('Steam sign-in was cancelled.'));
    rejectCredentials?.(new Error('Steam sign-in was cancelled.'));
  };
  let monitors: MonitorInfo[] = [
    {
      monitorId: 'DISPLAY-1',
      name: 'Monitor 1: 27" 4K',
      width: 3840,
      height: 2160,
      scaleFactor: 2.0,
      refreshRateHz: 60,
      isPrimary: true,
      isPortrait: false,
      userPaused: false,
      policyState: 'playing',
      activeSource: { kind: 'photo_api' },
      activeWallpaperId: null,
      volume: 1,
    },
    {
      monitorId: 'DISPLAY-2',
      name: 'Monitor 2: 24" Vertical',
      width: 1440,
      height: 2560,
      scaleFactor: 1.0,
      refreshRateHz: 75,
      isPrimary: false,
      isPortrait: true,
      userPaused: false,
      policyState: 'playing',
      activeSource: { kind: 'workshop', wallpaperId: 'workshop:2841928371' },
      activeWallpaperId: 'workshop:2841928371',
      volume: 0.6,
    },
  ];
  let playlists: Playlist[] = [
    {
      playlistId: 'demo-playlist-1',
      name: 'Evening Mix',
      mode: 'mixed',
      intervalSeconds: 900,
      items: [{ kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: 'workshop:2841928371' }, { kind: 'photo_api_draw' }],
    },
  ];
  // Deep clone: `playlist_list` results must never alias the live rows
  // (items arrays included).
  const playlistsForRead = (): Playlist[] => safeClone([...playlists].sort(comparePlaylistsForRead));
  /** Canonical playlist-id resolution (Rust db `resolve_stored_playlist_id` /
   *  `stored_playlist_ids_trim_eq`): trim the input id, prefer the exact
   *  stored spelling, else the first stored row whose trimmed id matches —
   *  a padded apply/delete id resolves the stored playlist instead of
   *  missing it (and a padded stored spelling resolves a clean input). */
  const findPlaylistByTrimmedId = (playlistId: string): Playlist | undefined => {
    const trimmed = rustTrim(playlistId);
    return playlists.find((p) => p.playlistId === trimmed)
      ?? playlists.find((p) => rustTrim(p.playlistId) === trimmed);
  };
  const presets: WallpaperPreset[] = [];
  /** Save time per preset id (the wire type carries no `createdAt`): the
   *  backend lists presets `ORDER BY created_at, preset_id`, so same-ms
   *  saves order by the id's BINARY (code-unit) order — where `…-10` sorts
   *  BEFORE `…-9` — not by insertion order. */
  const presetCreatedAtById = new Map<string, number>();
  /** Current item index per monitor showing a playlist (for `playback_next`). */
  const playlistIndexByMonitor = new Map<string, { playlistId: string; index: number }>();

  // --- Span-mode routing (backend `is_span_mode` + `WallpaperHost::span_route` /
  // `route_apply` / `routed_entry_id`) -------------------------------------
  // In span mode the span-source monitor's runtime is drawn on every display:
  // a Photo/Scene apply for a secondary lands on the SOURCE entry (the
  // secondary derives it at read), lock-screen stills capture from the
  // source, and the audible volume is the source's. The span source is the
  // primary display (the mock has no geometry for the origin rule; DISPLAY-1
  // is both primary and first). Web/Video/Application runtimes are pinned
  // per-display and never route (and block routing onto a pinned source).
  const spanSourceMonitor = (): MonitorInfo | null =>
    (settings.multiMonitorMode === 'span' ? (monitors.find((m) => m.isPrimary) ?? monitors[0] ?? null) : null);
  const monitorWallpaperType = (m: MonitorInfo): string | undefined =>
    (m.activeWallpaperId ? wallpapers.find((w) => w.wallpaperId === m.activeWallpaperId)?.type : undefined);
  const isNativePinnedMonitor = (m: MonitorInfo): boolean => {
    const t = monitorWallpaperType(m);
    return t === 'web' || t === 'video' || t === 'application';
  };
  /** Source runtime the renderer would draw spanned (Photo/Scene only). */
  const isSpanEligibleMonitor = (m: MonitorInfo): boolean => {
    if (isNativePinnedMonitor(m)) return false;
    if (m.activeSource.kind === 'photo_api' || m.activeSource.kind === 'playlist') return true;
    if (m.activeSource.kind === 'workshop') return monitorWallpaperType(m) === 'scene';
    return false;
  };
  /** Installed-entry routing (`routed_entry_id`): what `monitorId` draws NOW. */
  const routedDrawId = (monitorId: string): string => {
    const source = spanSourceMonitor();
    if (!source || source.monitorId === monitorId) return monitorId;
    const target = monitors.find((m) => m.monitorId === monitorId);
    if (!target || isNativePinnedMonitor(target)) return monitorId;
    return isSpanEligibleMonitor(source) ? source.monitorId : monitorId;
  };
  /** Apply-time routing (`route_apply`): where an incoming GPU (Photo/Scene)
   *  apply for `target` lands. A pinned source blocks routing; the target's
   *  current pin does not. */
  const routedApplyId = (monitorId: string, incomingGpu: boolean): string => {
    if (!incomingGpu) return monitorId;
    const source = spanSourceMonitor();
    if (!source || source.monitorId === monitorId) return monitorId;
    return isNativePinnedMonitor(source) ? monitorId : source.monitorId;
  };
  /** Displays that PRESENT the runtime installed on `landedId`: every spanned
   *  secondary draws the span source's generation, so a GPU (Photo/Scene)
   *  install on the source announces `wallpaper://loaded` once PER presenting
   *  display (source + spanned secondaries), like the Rust render loop
   *  (`desktop_host.rs` presented-per-display emission) — a single loaded for
   *  the landed/requested id alone leaves the other presenting displays'
   *  error cards uncleared. A just-installed Photo/Scene makes a span source
   *  eligible even when its prior entry was `none`, so non-pinned displays
   *  routed to the source on apply present it too. Falls back to the landed
   *  id alone for an unconnected explicit target (not a live display). */
  const presentingMonitorIdsFor = (landedId: string): string[] => {
    const source = spanSourceMonitor();
    const presenting = monitors
      .filter((m) => routedDrawId(m.monitorId) === landedId
        || (source !== null && landedId === source.monitorId && !isNativePinnedMonitor(m)
          && routedApplyId(m.monitorId, true) === landedId))
      .map((m) => m.monitorId);
    return presenting.length > 0 ? presenting : [landedId];
  };
  const emitLoadedForPresenting = (landedId: string, wallpaperId: string | null): void => {
    for (const monitorId of presentingMonitorIdsFor(landedId)) {
      emitEvent('wallpaper://loaded', { monitorId, wallpaperId });
    }
  };
  // Clobbered span-source stash (Rust `clobbered_span_source`, drained by
  // `set_span_source`): a routed apply overwrites the span-source ENTRY's
  // source fields, and without a stash that overwrite is permanent — on
  // un-span the source display would keep the secondary's applied source
  // instead of its own. Simplified mock mirror: keyed by
  // `(span source, target)`, the FIRST routed overwrite for a key records
  // the source entry's previous fields (later overwrites only refresh
  // `written`, unless the source diverged from `written` meanwhile — a
  // direct apply landed — in which case `previous` refreshes to the
  // fields this write clobbers, unless another entry's `written` explains
  // the standing fields). Drained when the span source is cleared/changed
  // (settings multiMonitorMode leaving `span`): chain-unwind in seq order
  // (standing write first) restores `previous` to the source entry while
  // it still matches `written`; unmatched entries are discarded (mock
  // targets already carry their written fields from apply time, so no
  // materialization step is needed here).
  type SpanSourceFields = { activeSource: WallpaperSource; activeWallpaperId: string | null };
  const clobberedSpanSources = new Map<string, { sourceId: string; targetId: string; previous: SpanSourceFields; written: SpanSourceFields; seq: number }>();
  let clobberedSpanSeq = 0;
  const spanFieldsEqual = (a: SpanSourceFields, b: SpanSourceFields): boolean =>
    a.activeWallpaperId === b.activeWallpaperId
    && JSON.stringify(a.activeSource) === JSON.stringify(b.activeSource);
  const stashClobberedSpanSource = (sourceId: string, targetId: string, written: SpanSourceFields): void => {
    if (sourceId === targetId) return;
    const sourceEntry = monitors.find((m) => m.monitorId === sourceId);
    if (!sourceEntry) return;
    const current: SpanSourceFields = { activeSource: sourceEntry.activeSource, activeWallpaperId: sourceEntry.activeWallpaperId };
    const key = `${sourceId}\0${targetId}`;
    const existing = clobberedSpanSources.get(key);
    if (!existing) {
      clobberedSpanSources.set(key, { sourceId, targetId, previous: current, written, seq: ++clobberedSpanSeq });
      return;
    }
    const pendingSuccessor = [...clobberedSpanSources.entries()].some(([k, e]) =>
      k !== key && e.sourceId === sourceId && spanFieldsEqual(e.written, current));
    if (!spanFieldsEqual(current, existing.written) && !pendingSuccessor) existing.previous = current;
    existing.written = written;
    existing.seq = ++clobberedSpanSeq;
  };
  const drainClobberedSpanSources = (): void => {
    if (clobberedSpanSources.size === 0) return;
    for (;;) {
      let headKey: string | null = null;
      let headSeq = -1;
      for (const [key, entry] of clobberedSpanSources) {
        const sourceEntry = monitors.find((m) => m.monitorId === entry.sourceId);
        if (!sourceEntry || entry.seq <= headSeq) continue;
        if (!spanFieldsEqual({ activeSource: sourceEntry.activeSource, activeWallpaperId: sourceEntry.activeWallpaperId }, entry.written)) continue;
        headKey = key;
        headSeq = entry.seq;
      }
      if (headKey === null) break;
      const entry = clobberedSpanSources.get(headKey)!;
      clobberedSpanSources.delete(headKey);
      monitors = monitors.map((m) => (m.monitorId === entry.sourceId
        ? { ...m, activeSource: entry.previous.activeSource, activeWallpaperId: entry.previous.activeWallpaperId } : m));
    }
    clobberedSpanSources.clear();
  };
  // `wallpaper://span-unsupported` (Rust render loop): emitted ONCE per
  // (monitor, generation) while span is on for a monitor whose installed
  // runtime is Web/Video/Application. A generation bumps on every pinned
  // INSTALL on that monitor (direct apply or playlist item), so a
  // reinstall re-notifies but a span off→on toggle or an unrelated
  // settings update does not.
  const spanUnsupportedGenerationByMonitor = new Map<string, number>();
  const spanUnsupportedNotified = new Set<string>();
  const maybeEmitSpanUnsupported = (monitorId: string, wallpaperId: string | null): void => {
    if (!spanSourceMonitor()) return;
    let generation = spanUnsupportedGenerationByMonitor.get(monitorId);
    if (generation === undefined) {
      // Pinned runtime with no install note (initial fixtures): synthesize
      // a generation so a switch-to-span still notifies exactly once.
      generation = 1;
      spanUnsupportedGenerationByMonitor.set(monitorId, generation);
    }
    const key = `${monitorId}\0${generation}`;
    if (spanUnsupportedNotified.has(key)) return;
    spanUnsupportedNotified.add(key);
    emitEvent('wallpaper://span-unsupported', {
      monitorId,
      wallpaperId,
      message: 'Span applies to photos and scenes; this wallpaper stays on its own display.',
    });
  };
  const noteSpanUnsupportedInstall = (monitorId: string, wallpaperId: string | null): void => {
    const type = wallpaperId ? wallpapers.find((w) => w.wallpaperId === wallpaperId)?.type : undefined;
    if (type !== 'web' && type !== 'video' && type !== 'application') return;
    spanUnsupportedGenerationByMonitor.set(monitorId, (spanUnsupportedGenerationByMonitor.get(monitorId) ?? 0) + 1);
    maybeEmitSpanUnsupported(monitorId, wallpaperId);
  };
  const emitSpanUnsupportedForInstalledPinned = (): void => {
    for (const m of monitors) {
      if (isNativePinnedMonitor(m)) maybeEmitSpanUnsupported(m.monitorId, m.activeWallpaperId);
    }
  };
  /** Pinned-draw refusal (Rust `rotate_photo_for_locked_monitor` guard):
   *  the REQUESTED monitor is pinned to its own Web/Video/Application
   *  runtime but the draw would land on a DIFFERENT routed (span-source)
   *  entry — drawing would clobber the span source while the pinned
   *  display never changes. Checked against the entries as they are
   *  BEFORE any source rewrite (a rewrite to photo_api/null destroys the
   *  pinned evidence `rotate`'s own guard keys on). Returns the refusal
   *  message, or null when the draw may proceed (including routing that
   *  lands on the monitor itself, which replaces its own runtime). */
  const pinnedDrawRefusal = (monitorId: string, landedId: string): string | null => {
    if (landedId === monitorId) return null;
    const requested = monitors.find((m) => m.monitorId === monitorId);
    if (requested && isNativePinnedMonitor(requested)) {
      return `display ${monitorId} is showing a Web, video or application wallpaper; photo rotation would land on the span source instead`;
    }
    return null;
  };
  /** `monitors_list` read (Rust `monitors_list` +
   *  `reported_drawn_source_wallpaper`, commands/monitor.rs): a spanned
   *  secondary reports the DRAWN (routed span-source) entry's
   *  `activeSource`/`activeWallpaperId` AND volume — exactly like the
   *  routed volume — because its own entry/persisted source are stale
   *  leftovers its display never draws. (Routed applies still record the
   *  applied source on the requested entry internally; that persisted
   *  source is only for restore after un-spanning, never reported while
   *  routed.) */
  const monitorsForRead = (): MonitorInfo[] => {
    // Rust `monitors_list` (monitor.rs) has no per-display refresh rate: it
    // reports the PRIMARY display's measured rate for EVERY monitor, so the
    // fixtures' differing rates (DISPLAY-2's 75) must normalize to the
    // primary's (60) on read — the internal fixture values stay untouched.
    const primaryRefreshRateHz = (monitors.find((m) => m.isPrimary) ?? monitors[0])?.refreshRateHz;
    // Rust stamps the host span source UNCONDITIONALLY whenever span mode
    // is on with more than one display (`host.span_source()` — primary):
    // a pinned/`none` source or a secondary routed nowhere does not omit
    // it. Mirror that here instead of deriving it from routed eligibility.
    const spanSourceId = monitors.length > 1 ? spanSourceMonitor()?.monitorId : undefined;
    return monitors.map((m) => {
      const base0 = primaryRefreshRateHz !== undefined && m.refreshRateHz !== primaryRefreshRateHz
        ? { ...m, refreshRateHz: primaryRefreshRateHz }
        : m;
      const base = spanSourceId ? { ...base0, spanSourceId } : base0;
      const routedId = routedDrawId(m.monitorId);
      if (routedId === m.monitorId) return base;
      const source = monitors.find((x) => x.monitorId === routedId);
      if (!source) return base;
      return { ...base, activeSource: source.activeSource, activeWallpaperId: source.activeWallpaperId, volume: source.volume };
    });
  };

  /** Whether a photo matches the active featured/albums filter (backend
   *  `list_unused_queue` scoping; orientation is not part of the status filter). */
  const matchesActivePhotoFilter = (photo: PhotoItem): boolean => {
    if (blacklistedIds.has(photo.id)) return false;
    const featuredOnlyEffective = filterMode === 'featured' || (filterMode === 'albums' && featuredOnly);
    if (featuredOnlyEffective && !photo.featured) return false;
    if (filterMode === 'albums') {
      const enabledSlugs = savedAlbums.filter((a) => a.isEnabled).map((a) => a.albumSlug);
      if (enabledSlugs.length === 0) return false;
      if (!enabledSlugs.includes(photo.albumSlug)) return false;
    }
    return true;
  };

  /** Overrides that generate a photo matching the active featured/albums filter
   *  (null = the filter matches nothing, e.g. Albums with none enabled). */
  const activePhotoFilterOverrides = (): Partial<PhotoItem> | null => {
    const overrides: Partial<PhotoItem> = {};
    const featuredOnlyEffective = filterMode === 'featured' || (filterMode === 'albums' && featuredOnly);
    if (featuredOnlyEffective) overrides.featured = true;
    if (filterMode === 'albums') {
      const enabledSlugs = savedAlbums.filter((a) => a.isEnabled).map((a) => a.albumSlug);
      if (enabledSlugs.length === 0) return null;
      overrides.albumSlug = enabledSlugs[0];
      overrides.albumUrl = `https://iantruongphotography.com/album/${enabledSlugs[0]}`;
    }
    return overrides;
  };

  /** Backend `list_favorite_photos` order: `ORDER BY last_shown_at DESC,
   *  downloaded_at DESC, id` (NULL `last_shown_at` sorts last under DESC). */
  const compareFavoritePhotos = (a: PhotoItem, b: PhotoItem): number =>
    ((b.lastShownAt ?? -1) - (a.lastShownAt ?? -1))
    || ((b.downloadedAt ?? 0) - (a.downloadedAt ?? 0))
    || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0);

  const photoStatus = (): PhotoStatus => {
    rollDownloadsToday();
    return {
    filterMode,
    featuredOnly: filterMode === 'featured' || (filterMode === 'albums' && featuredOnly),
    // Raw persisted preference, un-derived from the filter mode (both spellings:
    // the backend wire name is camelCase, the snake_case alias matches the
    // backend field name).
    featuredOnlyPersisted: featuredOnly,
    featured_only_persisted: featuredOnly,
    // Deep-cloned items: mutating a returned/emitted status (the
    // `photo_get_status` result or any `photo-queue://updated` payload,
    // which is this same object) must never alias the live pools.
    unusedQueue: safeClone(queue.filter(matchesActivePhotoFilter)),
    favoritePhotos: safeClone([...favorites.values()].sort(compareFavoritePhotos)),
    // IPC-style copy: mutating the returned status (or its per-monitor
    // photos) must never alias the live assignment map.
    currentPhotoByMonitor: safeClone(currentByMonitor),
    cachedBytes,
    maxCacheBytes: settings.maxPhotoCacheBytes,
    historyCount: totalHistory(),
    blacklistCount: blacklistedIds.size,
    isRefilling,
    rateLimitRemaining: rateLimitRemainingNow(),
    offline: false,
    showingCachedOnly: false,
    downloadsToday,
    downloadsPerDay: settings.photoDownloadsPerDay ?? 48,
    albumTitles: {
      ...Object.fromEntries(catalog.map((c) => [c.slug, c.title])),
      ...Object.fromEntries(savedAlbums.map((a) => [a.albumSlug, a.displayName])),
    },
    };
  };

  const updatePhoto = (id: string, patch: Partial<PhotoItem>) => {
    // Keep the favorites copy in sync with every other pool: a second copy
    // that patches miss would serve a stale `lastShownAt`/`isFavorite`
    // forever (callers read favorites as the same single photo record).
    const favoriteCopy = favorites.get(id);
    if (favoriteCopy) favorites.set(id, { ...favoriteCopy, ...patch });
    queue = queue.map((p) => (p.id === id ? { ...p, ...patch } : p));
    const pooled = shownPool.get(id);
    if (pooled) shownPool.set(id, { ...pooled, ...patch });
    currentByMonitor = Object.fromEntries(
      Object.entries(currentByMonitor).map(([k, p]) => [k, p && p.id === id ? { ...p, ...patch } : p])
    );
  };

  /** Retain a photo leaving a display in the previously-shown pool (never a
   *  blacklisted one: the backend keeps blacklisted ids out of every pool). */
  const rememberShownPhoto = (photo: PhotoItem | null | undefined) => {
    if (photo && !blacklistedIds.has(photo.id)) shownPool.set(photo.id, photo);
  };
  const retireDisplayPhoto = (monitorId: string) => rememberShownPhoto(currentPhotoForMonitor(monitorId));

  /** Backend `download_budget`: daily limit (`0` = unlimited), but always enough to
   *  have 3 photos cached. Cached counts only photos matching the filter
   *  (`count_cached_for_filter`: on disk, not blacklisted, filter clause —
   *  featured/albums scoping here), distinct ids across queued + on-screen +
   *  favorited + previously-shown pools. Defaults to the active filter; a
   *  caller-supplied predicate (per-monitor rotation filter) counts its own. */
  const downloadBudget = (matches: (photo: PhotoItem) => boolean = matchesActivePhotoFilter): number => {
    rollDownloadsToday();
    const perDay = settings.photoDownloadsPerDay ?? 48;
    if (perDay === 0) return Number.POSITIVE_INFINITY;
    const cachedById = new Map<string, PhotoItem>();
    for (const p of queue) cachedById.set(p.id, p);
    for (const p of Object.values(currentByMonitor)) if (p) cachedById.set(p.id, p);
    for (const p of favorites.values()) cachedById.set(p.id, p);
    for (const p of shownPool.values()) cachedById.set(p.id, p);
    const cached = [...cachedById.values()].filter(matches).length;
    return Math.max(perDay - downloadsToday, 3 - cached, 0);
  };

  /** Backend `plan_cache_eviction` (incoming = 0): the budget counts only
   *  NON-favorite cached bytes (distinct queued + shown + on-screen), and
   *  the only candidates are non-favorite, already-shown, non-displayed
   *  photos, oldest `lastShownAt` first. Queued-but-unshown photos are
   *  NEVER evicted. Runs after every download commit in `refillQueue`
   *  (Rust evicts inside the download, after the row commits) and on a
   *  cache-limit change. */
  const evictOverCacheLimit = () => {
    const displayedIds = new Set(
      Object.values(currentByMonitor).filter((p): p is PhotoItem => !!p).map((p) => p.id),
    );
    const evictableById = new Map<string, PhotoItem>();
    for (const p of queue) if (!favorites.has(p.id) && !blacklistedIds.has(p.id)) evictableById.set(p.id, p);
    for (const p of shownPool.values()) if (!favorites.has(p.id) && !blacklistedIds.has(p.id)) evictableById.set(p.id, p);
    for (const p of Object.values(currentByMonitor)) {
      if (p && !favorites.has(p.id) && !blacklistedIds.has(p.id)) evictableById.set(p.id, p);
    }
    let bytesToFree = [...evictableById.values()].reduce((sum, p) => sum + p.bytes, 0) - settings.maxPhotoCacheBytes;
    if (bytesToFree <= 0) return;
    const poolCandidates = [...shownPool.values()]
      .filter((p) => !favorites.has(p.id) && !displayedIds.has(p.id) && !blacklistedIds.has(p.id))
      .sort((a, b) => (a.lastShownAt ?? 0) - (b.lastShownAt ?? 0));
    for (const photo of poolCandidates) {
      if (bytesToFree <= 0) break;
      shownPool.delete(photo.id);
      bytesToFree -= photo.bytes;
      cachedBytes = Math.max(0, cachedBytes - photo.bytes);
    }
  };

  /** Refill to the backend target of 5 unused photos *per filter*: with a `matches`
   *  predicate the cap counts only photos matching it, so 5 mismatching queued photos
   *  never block downloading a matching one (backend `refill_for_rotation`). */
  const refillQueue = (
    overridesFor?: () => Partial<PhotoItem> | null,
    matches?: (photo: PhotoItem) => boolean,
  ) => {
    const queuedCount = () => (matches ? queue.filter(matches).length : queue.length);
    let didExhaustionReset = false;
    while (queuedCount() < 5) {
      if (downloadBudget(matches ?? matchesActivePhotoFilter) <= 0) {
        // Backend exhaustion auto-reset (`queue.rs` refill +
        // `refill_for_rotation`'s budget-or-auto-reset gate): at the daily
        // download limit with EXACTLY nothing unused for this filter and
        // auto-reset on, the filtered shown history is reset (on-screen
        // photos keep theirs) and previously-shown cached photos become
        // unused again — refilling the queue with no downloads. Once per
        // refill call, like the backend's `did_reset`.
        if (!didExhaustionReset && settings.exhaustionAutoReset && queuedCount() === 0) {
          didExhaustionReset = true;
          // Scoped like Rust `reset_exhausted_filter_history(conn, filter,
          // displayed)`: only history rows matching THIS pass's filter
          // (featured / albums / orientation dimensions of the `matches`
          // predicate) are deleted — on-screen ids always keep theirs —
          // and only previously-shown photos matching it requeue. Clearing
          // ALL history / requeueing the whole shown pool would resurrect
          // photos the active filter excludes. Photo objects known in any
          // pool re-derive the dimensions (current metadata, like the Rust
          // cache clause); for history ids with no known object only the
          // album dimension is knowable, so they reset only when that
          // album is unrestricted by the other dimensions. The blacklist
          // exclusion lives in the requeue predicate, not the history
          // delete (Rust deletes blacklisted rows too), hence the
          // probe-id clone for the history-scope test.
          const scopeMatches = matches ?? matchesActivePhotoFilter;
          const displayedIds = new Set(
            Object.values(currentByMonitor).filter((p): p is PhotoItem => !!p).map((p) => p.id),
          );
          const knownById = new Map<string, PhotoItem>();
          for (const p of queue) knownById.set(p.id, p);
          for (const p of favorites.values()) knownById.set(p.id, p);
          for (const p of shownPool.values()) knownById.set(p.id, p);
          for (const p of Object.values(currentByMonitor)) if (p) knownById.set(p.id, p);
          const probeMatches = (albumSlug: string, featured: boolean, portrait: boolean): boolean => {
            try {
              return scopeMatches({
                id: '\u0000scope-probe',
                albumSlug,
                albumUrl: `https://iantruongphotography.com/album/${albumSlug}`,
                filePath: '',
                width: portrait ? 4000 : 6000,
                height: portrait ? 6000 : 4000,
                bytes: 0,
                featured,
                isFavorite: false,
                downloadedAt: 0,
                lastShownAt: null,
              });
            } catch { return false; }
          };
          const albumUnrestricted = (albumSlug: string): boolean =>
            probeMatches(albumSlug, true, false) && probeMatches(albumSlug, false, false)
            && probeMatches(albumSlug, true, true) && probeMatches(albumSlug, false, true);
          const removedByAlbum = new Map<string, number>();
          for (const [id, albumSlug] of [...historyPhotoIds]) {
            if (displayedIds.has(id)) continue;
            const known = knownById.get(id);
            const inScope = known
              ? scopeMatches({ ...known, id: '\u0000scope-probe' })
              : albumUnrestricted(albumSlug);
            if (!inScope) continue;
            historyPhotoIds.delete(id);
            removedByAlbum.set(albumSlug, (removedByAlbum.get(albumSlug) ?? 0) + 1);
          }
          const onScreen = onScreenCountByAlbum();
          for (const albumSlug of [...historyByAlbum.keys()]) {
            if (albumUnrestricted(albumSlug)) {
              // Every photo of this album is in scope: its aggregate count
              // (including seeded rows with no mock photo object) resets
              // to the on-screen keep count, like the album-scoped
              // `photo_reset_history` branch.
              const keep = onScreen.get(albumSlug) ?? 0;
              if (keep > 0) historyByAlbum.set(albumSlug, keep);
              else historyByAlbum.delete(albumSlug);
            } else {
              const removed = removedByAlbum.get(albumSlug) ?? 0;
              if (removed > 0) {
                const next = Math.max(0, (historyByAlbum.get(albumSlug) ?? 0) - removed);
                if (next > 0) historyByAlbum.set(albumSlug, next);
                else historyByAlbum.delete(albumSlug);
              }
            }
          }
          returnShownPoolToQueue(null, scopeMatches);
          continue;
        }
        break;
      }
      // A null override means the active filter matches nothing (e.g. Albums with no
      // album enabled): the backend refill downloads nothing in that case either.
      const overrides = overridesFor ? overridesFor() : {};
      if (!overrides) break;
      // Rate-limit gate (Rust `can_make_request`): at zero remaining in
      // the sliding 300s window the refill stops consuming entirely —
      // no photo is made — until the oldest timestamps age out.
      if (!rateLimitBudgetAvailable()) break;
      const p = makePhoto(overrides);
      queue = [...queue, p];
      cachedBytes += p.bytes;
      rollDownloadsToday();
      downloadsToday += 1;
      recordRateLimitRequest();
      // Backend download commit evicts over-budget oldest-shown photos
      // (`evict_old_cached_files_preserving_history` after the insert):
      // the just-downloaded row counts toward the total but is itself
      // never a candidate (unshown), exactly like the Rust commit point.
      evictOverCacheLimit();
    }
  };

  /** Host-entry empty-photo runtime state (Rust `ActiveRuntime::Photo {
   *  path: None }` installed on a host ENTRY), tracked distinctly from the
   *  DB assignment map (`currentByMonitor`): the two diverge in span mode —
   *  a routed draw assigns under the REQUESTED carrier while its runtime
   *  installs on the span source, and a no-replacement blacklist clear
   *  installs Photo{None} on the routed source while a stale assignment
   *  for a different photo can remain on that entry. Keying emptiness on
   *  the assignment alone therefore missed a routed Photo{None} on the
   *  span source forever (its stale assignment read as "showing").
   *  Marked where an empty Photo change installs on an entry; cleared
   *  where a photo (or any non-empty runtime) installs there instead. */
  const emptyPhotoRuntimeEntries = new Set<string>();
  const markEmptyPhotoRuntime = (entryId: string): void => { emptyPhotoRuntimeEntries.add(entryId); };
  const clearEmptyPhotoRuntime = (entryId: string): void => { emptyPhotoRuntimeEntries.delete(entryId); };
  const clearEmptyPhotoRuntimes = (...entryIds: string[]): void => {
    for (const entryId of entryIds) emptyPhotoRuntimeEntries.delete(entryId);
  };

  /** Backend `show_photos_on_empty_displays` parity: after a successful refill,
   *  displays left with an empty Photo{None} runtime (Photos-API or playlist
   *  source, no active wallpaper, no current photo) draw a photo now instead
   *  of sitting empty until their next rotation. Pinned/workshop/none displays
   *  and displays showing a wallpaper are never touched. Emptiness keys on
   *  the HOST runtime state of the drawn entry (see above), not on this
   *  entry's own assignment: a routed Photo{None} on the span source redraws
   *  even with a stale assignment on the source, and a photo drawn onto the
   *  source via a secondary carrier (assignment on the secondary) is showing
   *  even though the source's own assignment is null. */
  const drawOnEmptyPhotoDisplays = () => {
    for (const monitor of monitors) {
      const hasEmptyHostRuntime = emptyPhotoRuntimeEntries.has(monitor.monitorId);
      const drawnPhotoPresent = currentPhotoForMonitor(monitor.monitorId) !== null
        || monitors.some((m) => routedDrawId(m.monitorId) === monitor.monitorId
          && currentPhotoForMonitor(m.monitorId) !== null);
      const isEmptyPhotoDisplay = (monitor.activeSource.kind === 'photo_api' || monitor.activeSource.kind === 'playlist')
        && monitor.activeWallpaperId === null
        && (hasEmptyHostRuntime || !drawnPhotoPresent);
      if (!isEmptyPhotoDisplay) continue;
      // Drawn-entry attribution (Rust `empty_photo_displays`:
      // `routed_entry_id(id) == id`): a stranded empty entry whose display
      // actually draws a DIFFERENT (span-source) entry is stale leftovers
      // — the drawn runtime is the source's (listed under the source id),
      // so rotating this entry would draw over a photo already showing.
      // `routedDrawId` is the mock's `routed_entry_id`: under a missing/
      // `None`-active span source it falls back to the display's own id,
      // so a genuinely stranded own entry still draws.
      if (routedDrawId(monitor.monitorId) !== monitor.monitorId) continue;
      try { rotate(monitor.monitorId, true); } catch { /* still no photo to draw */ }
    }
  };

  /** Photo orientation for the per-orientation refill passes: portrait only
   *  when both dimensions are known and height > width (unknown dimensions
   *  classify as landscape, as the existing per-orientation passes do). */
  const orientationOfPhoto = (photo: PhotoItem): 'landscape' | 'portrait' =>
    (photo.width !== null && photo.height !== null && photo.height > photo.width ? 'portrait' : 'landscape');

  /** Backend `trigger_refill` shape, shared by the scheduled and awaited paths:
   *  with orientation skipping on, loop the orientations present among the live
   *  displays (landscape first, portrait second; no displays = landscape only)
   *  and top EACH orientation's unused count to the target of 5 — not one shared
   *  pool. With skipping off it is one unoriented pass. */
  const refillActiveFilterByOrientation = () => {
    if (!settings.skipMismatchedOrientation) {
      refillQueue(activePhotoFilterOverrides, matchesActivePhotoFilter);
      return;
    }
    const present = new Set(monitors.map((m) => (m.height > m.width ? 'portrait' : 'landscape')));
    const orientations = (['landscape', 'portrait'] as const)
      .filter((o) => present.has(o) || (monitors.length === 0 && o === 'landscape'));
    for (const orientation of orientations) {
      const portrait = orientation === 'portrait';
      const matchesOrientation = (photo: PhotoItem): boolean =>
        matchesActivePhotoFilter(photo) && orientationOfPhoto(photo) === orientation;
      const overridesForOrientation = (): Partial<PhotoItem> | null => {
        const base = activePhotoFilterOverrides();
        if (!base) return null;
        return { ...base, width: portrait ? 4000 : 6000, height: portrait ? 6000 : 4000 };
      };
      refillQueue(overridesForOrientation, matchesOrientation);
    }
  };

  /** Scheduled filtered refill shared by `photo_trigger_refill` and `photo_retry_now`
   *  (backend both refill the active filter, retry also clears the backoff). */
  const scheduleActiveFilterRefill = () => {
    ensureNotUpdaterShutdown();
    isRefilling = true;
    emitEvent('photo-queue://updated', photoStatus());
    schedule(() => {
      // Execution-time recheck: shutdown requested while this was scheduled makes
      // the gated refill a silent no-op — no draw, no emit.
      if (updaterShutdownRequested) { isRefilling = false; return; }
      refillActiveFilterByOrientation();
      isRefilling = false;
      emitEvent('photo-queue://updated', photoStatus());
      drawOnEmptyPhotoDisplays();
    }, 600);
    return null;
  };

  /** The backend awaits `photo_trigger_refill` inside toggle/set-filter/reset-history,
   *  so the refill has landed (and status been emitted) by the time those commands
   *  return — run it inline here rather than scheduling it. */
  const runAwaitedActiveFilterRefill = () => {
    // Execution-time recheck (see the scheduled path): a refill gated by an
    // updater shutdown is ignored — no draw, no emit.
    if (updaterShutdownRequested) return;
    isRefilling = true;
    emitEvent('photo-queue://updated', photoStatus());
    refillActiveFilterByOrientation();
    isRefilling = false;
    emitEvent('photo-queue://updated', photoStatus());
    drawOnEmptyPhotoDisplays();
  };

  const rotate = (monitorId: string, fromPlaylistAdvance = false, allowUnconnected = false): PhotoItem => {
    // Source matters: rotating a photo onto a Workshop/none display must fail
    // like the backend, not silently show. An UNCONNECTED monitor also fails
    // for internal paths — but the explicit `photo_rotate_next` command
    // accepts a format-valid unconnected id like Rust (`select_rotation_targets`
    // returns the requested id, orientation landscape, source defaulting to
    // PhotoApi, and the draw persists an assignment): the handler passes
    // `allowUnconnected` for that path only (blank/>256 ids still reject in
    // the handler's `validate_monitor_id` mirror).
    // A playlist display may rotate only while its runtime is actually a photo
    // (backend `photo_rotation_allowed`): a playlist showing a Workshop item has no
    // photo runtime to advance. The locked playlist-advance path passes
    // `fromPlaylistAdvance`, switching that display to a photo item deliberately.
    const monitor = monitors.find((m) => m.monitorId === monitorId);
    if (!monitor && !allowUnconnected) throw new Error(`Monitor '${monitorId}' is not connected`);
    const isPortrait = monitor?.isPortrait ?? false;
    // The Rust rotation path FILTERS Workshop/None targets out
    // (`photo_rotation_allowed`), so an explicit `photo_rotate_next` on such a
    // display surfaces the empty-target error from `rotate_photo_targets` —
    // never the `playback_next` single/no-wallpaper texts (those belong only
    // to the `playback_next` handler below, which checks before calling here).
    if (monitor?.activeSource.kind === 'workshop' || monitor?.activeSource.kind === 'none') {
      throw new Error('No monitor is showing the Photos API source');
    }
    // Span routing (`route_apply(target, true)`): the drawn photo runtime
    // INSTALLS on the routed span-source entry, not the requested
    // monitor's shadow entry (Rust `rotate_photo_targets` groups by routed
    // entry and the host install routes there). Eligibility above still
    // keys on the REQUESTED monitor's own persisted source; only the
    // landing (previous/current photo) moves to `landedId`. Events below
    // keep the requested `monitorId` (Rust `show_prepared` emits the
    // logical/carrier id, never the routed source).
    const landedId = routedApplyId(monitorId, true);
    // Pinned-target guard (Rust `rotate_photo_next` target filter +
    // `rotate_photo_for_locked_monitor`): a monitor pinned to its own
    // per-display Web/Video/Application runtime whose draw would land on
    // the ROUTED span source is refused — the draw would clobber the span
    // source while the pinned display never changes. (A direct workshop-
    // source display already threw above; this covers the playlist/other
    // source showing a pinned item. When routing lands on the monitor
    // itself — no span, or the source is pinned/ineligible — the draw
    // replaces its own runtime and proceeds.)
    if (landedId !== monitorId && monitor && isNativePinnedMonitor(monitor)) {
      // Rust FILTERS pinned targets out of `rotate_photo_targets`, so a
      // span-pinned playlist secondary has no eligible rotation target at
      // all and surfaces the same empty-target error as every other
      // ineligible display — not a pinned-specific message.
      throw new Error('No monitor is showing the Photos API source');
    }
    if (monitor && monitor.activeSource.kind === 'playlist' && !fromPlaylistAdvance) {
      // Backend `photo_rotation_allowed`: explicit + Photo runtime (path Some
      // OR None) allows. An empty Photo{None} runtime (e.g. after a blacklist
      // with no replacement) has activeWallpaperId null and no current photo,
      // and an explicit rotation must be allowed to draw a replacement.
      // In span mode the Photo runtime Rust checks lives on the ROUTED
      // entry, so a spanned secondary passes only when the source entry
      // itself holds a photo runtime.
      const landedMonitor = monitors.find((m) => m.monitorId === landedId);
      // Rust `photo_runtime_on_drawn_entry`: a Photo runtime on the routed
      // entry counts; when the routed entry is MISSING or present-but-
      // `None`-active (a `none` span source has nothing span-eligible of
      // its own installed), the display draws its OWN entry instead, so an
      // own Photo runtime counts exactly like a routed one. Without the
      // fallback a spanned secondary under a none span wrongly rejects.
      const ownKind: string = monitor.activeSource.kind;
      const ownPhotoRuntime = monitor.activeWallpaperId === null
        && (ownKind === 'photo_api' || ownKind === 'playlist');
      const routedPhotoRuntime = !!landedMonitor && landedMonitor.activeWallpaperId === null
        && (landedMonitor.activeSource.kind === 'photo_api' || landedMonitor.activeSource.kind === 'playlist');
      const routedMissingOrNone = !landedMonitor || landedMonitor.activeSource.kind === 'none';
      const photoRuntime = landedId === monitorId
        ? monitor.activeWallpaperId === null
        : routedPhotoRuntime || (routedMissingOrNone && ownPhotoRuntime);
      if (!photoRuntime) throw new Error('No monitor is showing the Photos API source');
    }
    // The picked photo must match the active filter like the backend: featured-only
    // (derived from the filter mode: All→false, Featured→true, Albums→the saved
    // flag), Albums mode restricted to enabled saved albums (none enabled matches
    // nothing), and orientation when `skipMismatchedOrientation` is on.
    const matchesPhotoFilter = (photo: PhotoItem): boolean => {
      if (blacklistedIds.has(photo.id)) return false;
      const featuredOnlyEffective = filterMode === 'featured' || (filterMode === 'albums' && featuredOnly);
      if (featuredOnlyEffective && !photo.featured) return false;
      if (filterMode === 'albums') {
        const enabledSlugs = savedAlbums.filter((a) => a.isEnabled).map((a) => a.albumSlug);
        if (enabledSlugs.length === 0) return false;
        if (!enabledSlugs.includes(photo.albumSlug)) return false;
      }
      if (settings.skipMismatchedOrientation && photo.width !== null && photo.height !== null
        && (photo.height > photo.width) !== isPortrait) return false;
      return true;
    };
    const displayedIds = new Set(
      Object.values(currentByMonitor).filter((p): p is PhotoItem => !!p).map((p) => p.id),
    );
    // Refill filtered, like the backend's refill-for-rotation: when no queued photo
    // matches this monitor's filter (featured/albums/orientation), download matching
    // ones instead of giving up — and generate them matching, not at random.
    const filteredRefillOverrides = (): Partial<PhotoItem> | null => {
      const overrides: Partial<PhotoItem> = {};
      const featuredOnlyEffective = filterMode === 'featured' || (filterMode === 'albums' && featuredOnly);
      if (featuredOnlyEffective) overrides.featured = true;
      if (filterMode === 'albums') {
        const enabledSlugs = savedAlbums.filter((a) => a.isEnabled).map((a) => a.albumSlug);
        if (enabledSlugs.length === 0) return null;
        overrides.albumSlug = enabledSlugs[0];
        overrides.albumUrl = `https://iantruongphotography.com/album/${enabledSlugs[0]}`;
      }
      if (settings.skipMismatchedOrientation) {
        overrides.width = isPortrait ? 4000 : 6000;
        overrides.height = isPortrait ? 6000 : 4000;
      }
      return overrides;
    };
    let queueIndex = queue.findIndex((p) => matchesPhotoFilter(p) && !displayedIds.has(p.id));
    if (queueIndex < 0) {
      refillQueue(filteredRefillOverrides, matchesPhotoFilter);
      queueIndex = queue.findIndex((p) => matchesPhotoFilter(p) && !displayedIds.has(p.id));
    }
    let next: PhotoItem | undefined;
    if (queueIndex >= 0) {
      next = queue[queueIndex];
      queue = [...queue.slice(0, queueIndex), ...queue.slice(queueIndex + 1)];
    } else {
      // No queued photo matches: reuse a cached photo — backend pool order is
      // PreviouslyShown first, then Favorites — never one already on a display,
      // the current photo, or a filter mismatch. Nothing reusable left is an
      // error, not a silent re-show.
      // Recent-shown exclusion (Rust `recent_shown_exclusions`): keep out the
      // last `min(20, pool - 1)` shown photos of the pool (ordered
      // `last_shown_at DESC, id`, so at least one candidate always remains),
      // then pick the least-recently-shown remaining candidate (the mock's
      // deterministic analogue of the backend's RANDOM pick over the
      // non-excluded pool; never-shown = least recent, id breaks ties). If
      // the exclusion leaves nothing (e.g. every non-displayed candidate is
      // recent), retry the pool without it, like the backend `pop` retry.
      const pickReusableFromPool = (pool: Iterable<PhotoItem>): PhotoItem | undefined => {
        const eligible = [...pool].filter(matchesPhotoFilter);
        if (eligible.length === 0) return undefined;
        const currentId = currentPhotoForMonitor(monitorId)?.id;
        const notExcluded = (p: PhotoItem): boolean =>
          !displayedIds.has(p.id) && p.id !== currentId;
        const byLeastRecent = (a: PhotoItem, b: PhotoItem): number => {
          const at = a.lastShownAt ?? Number.NEGATIVE_INFINITY;
          const bt = b.lastShownAt ?? Number.NEGATIVE_INFINITY;
          return at !== bt ? at - bt : (a.id < b.id ? -1 : a.id > b.id ? 1 : 0);
        };
        const window = Math.min(20, Math.max(0, eligible.length - 1));
        const recentExclusions = new Set(
          eligible
            .filter((p) => p.lastShownAt !== null && p.lastShownAt !== undefined)
            .sort((a, b) => {
              const at = a.lastShownAt ?? Number.NEGATIVE_INFINITY;
              const bt = b.lastShownAt ?? Number.NEGATIVE_INFINITY;
              return at !== bt ? bt - at : (a.id < b.id ? -1 : a.id > b.id ? 1 : 0);
            })
            .slice(0, window)
            .map((p) => p.id),
        );
        const candidates = eligible
          .filter((p) => notExcluded(p) && !recentExclusions.has(p.id))
          .sort(byLeastRecent);
        if (candidates.length > 0) return candidates[0];
        if (recentExclusions.size === 0) return undefined;
        return eligible.filter(notExcluded).sort(byLeastRecent)[0];
      };
      const reusable = pickReusableFromPool(shownPool.values())
        ?? pickReusableFromPool(favorites.values());
      // This display IS a Photos-API (or photo-runtime playlist) target — the
      // no-monitor error is reserved for the source checks above; with no
      // reusable photo the backend reports no photo ready for this display.
      if (!reusable) throw new Error('No photo for this display yet. Try another photo source.');
      next = reusable;
    }
    // The photo the CARRIER assignment was showing is rotated away into
    // the previously-shown pool (still cached/favoritable); the new one
    // leaves the pool by showing. The assignment keys on the REQUESTED
    // (carrier) monitor — Rust `assign_photo_to_monitor(mid)` records
    // under the logical target `mid` of the draw, and
    // `current_photo_by_monitor` reports that row verbatim — never on the
    // routed span-source entry the runtime installs on. Keying the landed
    // entry left a secondary-targeted span draw invisible to the
    // secondary's own status row (stale until the source itself rotated).
    const previousCurrent = currentPhotoForMonitor(monitorId);
    if (previousCurrent && previousCurrent.id !== next.id) rememberShownPhoto(previousCurrent);
    shownPool.delete(next.id);
    const shown = { ...next, lastShownAt: Date.now() };
    // A rotation-drawn favorite's new `lastShownAt` must land in the
    // favorites copy too (single photo record): the backend writes it back
    // to the cache row, and `list_favorite_photos` order derives from it.
    if (favorites.has(shown.id)) favorites.set(shown.id, shown);
    currentByMonitor = { ...currentByMonitor, [monitorId]: shown };
    // The drawn photo runtime installs on the landed entry: it is no
    // longer an empty Photo runtime there.
    clearEmptyPhotoRuntime(landedId);
    recordShownInHistory(shown);
    const source = monitors.find((m) => m.monitorId === monitorId)?.activeSource ?? { kind: 'photo_api' };
    // Installed transition (`transition_for(source)` / Rust `show_prepared`):
    // a playlist source reports its OWN transition, not the global setting.
    // Deep-cloned payload: listeners must never alias (and mutate) the live
    // monitor source or the stored current photo through the emit.
    emitEvent('wallpaper://changed', { monitorId, source: safeClone(source), currentItem: safeClone(shown), transitionUsed: transitionForSource(source) });
    emitLoadedForPresenting(landedId, null);
    // Background refill, backend `needs_deck_refill` + `trigger_refill`
    // shape: per-orientation when orientation skipping is on — the check is
    // each PRESENT orientation's filtered unused count (<= 2 = threshold),
    // and the refill tops EACH present orientation to 5, not one combined
    // unoriented pool (which would leave a drained portrait queue unfilled
    // behind plenty of landscape photos, or vice versa). With skipping off
    // it is the single unoriented check/pass.
    const needsBackgroundRefill = (() => {
      if (!settings.skipMismatchedOrientation) {
        return queue.filter(matchesActivePhotoFilter).length <= 2;
      }
      const present = new Set(monitors.map((m) => (m.height > m.width ? 'portrait' : 'landscape')));
      return [...present].some((orientation) =>
        queue.filter((p) => matchesActivePhotoFilter(p) && orientationOfPhoto(p) === orientation).length <= 2);
    })();
    if (needsBackgroundRefill) {
      isRefilling = true;
      schedule(() => {
        // Execution-time recheck: a refill scheduled before an updater shutdown
        // must not draw or emit once the shutdown lands.
        if (updaterShutdownRequested) { isRefilling = false; return; }
        refillActiveFilterByOrientation();
        isRefilling = false;
        emitEvent('photo-queue://updated', photoStatus());
        drawOnEmptyPhotoDisplays();
      }, 800);
    }
    emitEvent('photo-queue://updated', photoStatus());
    // Deep-cloned return: the caller must never alias the stored current
    // photo (the very object `shown` above is kept as) through the result.
    return safeClone(shown);
  };

  /** Mirror of backend `parse_album_slug` (models.rs), in Rust ORDER:
   *  Rust-trim (NOT JS trim: U+0085 is trimmed, U+FEFF is not), cut the
   *  query/fragment FIRST (a `/album/<other>` inside `?…`/`#…` must not
   *  override the real slug, and a trailing slash before `?…` still trims),
   *  drop trailing slashes, take the segment after the FIRST `/album/`
   *  (else last `/`) — any further path segment after that first slug
   *  segment rejects — Rust-trim + lowercase, and reject empty, the
   *  literal `album` segment (an empty-slug URL's last component),
   *  over-256-char, leading/trailing/consecutive-hyphen, and anything
   *  beyond ASCII letters/digits/`-`. Kept in sync with the store and
   *  importLinks copies. */
  const parseAlbumSlug = (input: string): string | null => {
    const path = rustTrim(input).split(/[?#]/)[0].replace(/\/+$/, '');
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
  };

  /** Distinct on-screen photo count per album, for history resets that must
   *  preserve the photos currently displayed (backend exclusion clause). */
  const onScreenCountByAlbum = (): Map<string, number> => {
    const counts = new Map<string, number>();
    const seen = new Set<string>();
    for (const photo of Object.values(currentByMonitor)) {
      if (!photo || seen.has(photo.id)) continue;
      seen.add(photo.id);
      counts.set(photo.albumSlug, (counts.get(photo.albumSlug) ?? 0) + 1);
    }
    return counts;
  };

  /** Backend `reset_exhausted_filter_history` re-queue half: once the history
   *  rows are deleted (on-screen ids excepted), previously-shown cached photos
   *  of the reset scope(s) are unused again and return to the queue; the
   *  shown-pool shrinks to match (on-screen, blacklisted and other albums'
   *  photos stay put). Evicted photos are gone from the pool, so they cannot
   *  return — consistent with their files being absent. */
  const returnShownPoolToQueue = (albumSlug: string | null, matches?: (photo: PhotoItem) => boolean) => {
    const displayedIds = new Set(
      Object.values(currentByMonitor).filter((p): p is PhotoItem => !!p).map((p) => p.id),
    );
    const queuedIds = new Set(queue.map((p) => p.id));
    for (const photo of [...shownPool.values()]) {
      // With a predicate (the exhaustion reset's current-pass filter:
      // featured/albums/orientation) only photos matching it requeue;
      // otherwise the album equality scope of `photo_reset_history`.
      if (matches ? !matches(photo) : albumSlug !== null && photo.albumSlug !== albumSlug) continue;
      if (displayedIds.has(photo.id) || blacklistedIds.has(photo.id) || queuedIds.has(photo.id)) continue;
      shownPool.delete(photo.id);
      queue = [...queue, photo];
      queuedIds.add(photo.id);
    }
  };

  // Mirrors the backend `workshop_id.rs` exactly (via the shared frontend parser):
  // exact steamcommunity hosts, filedetails paths, 6–12 digit ids only — no digit
  // run plucked from an unrelated host or a 13-digit number.
  const parseWorkshopId = (urlOrId: unknown): string => {
    // Serde parity: the Rust argument is a `String`, so a numeric/array/other
    // non-string value fails deserialization instead of being String()-coerced
    // into a parseable id.
    if (typeof urlOrId !== 'string') {
      throw new Error(`Invalid Steam Workshop URL or ID: ${String(urlOrId ?? '')}`);
    }
    const id = parseSteamWorkshopId(urlOrId);
    // Backend `parse_workshop_url_or_id` reports the JS-trimmed input.
    if (!id) throw new Error(`Invalid Steam Workshop URL or ID: ${urlOrId.trim()}`);
    return id;
  };

  const previewFor = (workshopId: string): WorkshopPreview => {
    const existing = wallpapers.find((w) => w.workshopId === workshopId);
    return {
      workshopId,
      title: existing?.title ?? `Workshop Wallpaper #${workshopId}`,
      description: existing?.projectJson.description ?? 'A Wallpaper Engine Workshop item (browser preview data).',
      previewUrl: existing?.previewPath ?? svgThumb('#6366f1', '#0f172a', `#${workshopId}`),
      fileSizeBytes: existing?.bytes ?? 160 * MB,
      // Deep clone: the returned preview must never alias (and let callers
      // mutate) the stored wallpaper's `projectJson.tags` array.
      tags: safeClone(existing?.projectJson.tags ?? ['Scene']),
      timeUpdated: Math.floor(Date.now() / 1000) - 86400 * 3,
    };
  };

  /** Canonical numeric-twin key — exact Rust `canonical_workshop_wallpaper_id`
   *  parity (db.rs): Rust-trim the OUTER spelling, then require the exact
   *  LOWERCASE `workshop:` prefix (`strip_prefix`, case-sensitive) followed
   *  by ASCII digits ONLY (no second trim: `workshop: 123` rejects; bare
   *  digits and `Workshop:`/`WORKSHOP:` spellings reject). Leading zeros
   *  stripped (all-zero -> `workshop:0`). Anything else has no canonical
   *  key (null), so only true numeric workshop twins compare equal. */
  const canonicalNumericWallpaperKey = (value: unknown): string | null => {
    try {
      if (typeof value !== 'string') return null;
      const trimmed = rustTrim(value);
      if (!trimmed.startsWith('workshop:')) return null;
      const digits = trimmed.slice('workshop:'.length);
      if (!/^[0-9]+$/.test(digits)) return null;
      const canonicalDigits = digits.replace(/^0+/, '');
      return `workshop:${canonicalDigits === '' ? '0' : canonicalDigits}`;
    } catch { return null; }
  };

  /** Wallpaper-id equivalence for the mock: trim-equivalent spellings, or
   *  canonical numeric twins (see `canonicalNumericWallpaperKey`). */
  const wallpaperIdsEquivalentForMock = (a: unknown, b: unknown): boolean => {
    try {
      if (typeof a !== 'string' || typeof b !== 'string') return false;
      const trimmedA = rustTrim(a);
      if (trimmedA !== '' && trimmedA === rustTrim(b)) return true;
      const keyA = canonicalNumericWallpaperKey(a);
      return keyA !== null && keyA === canonicalNumericWallpaperKey(b);
    } catch { return false; }
  };

  /** Trim-resolve a wallpaper id (Rust db `resolve_stored_wallpaper_id`):
   *  Rust-trim the input, prefer the exact stored spelling of the trimmed
   *  id, else the first stored row whose trimmed id matches, else the
   *  first canonical numeric twin. Non-string input resolves nothing.
   *  Returns the stored row (callers use its canonical `wallpaperId` for
   *  every secondary lookup/write). */
  const resolveWallpaperByTrimmedId = (wallpaperId: unknown): WallpaperItem | undefined => {
    if (typeof wallpaperId !== 'string') return undefined;
    const trimmed = rustTrim(wallpaperId);
    const canonicalKey = canonicalNumericWallpaperKey(wallpaperId);
    return wallpapers.find((x) => x.wallpaperId === trimmed)
      ?? wallpapers.find((x) => rustTrim(x.wallpaperId) === trimmed)
      ?? (canonicalKey !== null
        ? wallpapers.find((x) => canonicalNumericWallpaperKey(x.wallpaperId) === canonicalKey)
        : undefined);
  };

  const findWallpaper = (wallpaperId: unknown) => {
    const w = resolveWallpaperByTrimmedId(wallpaperId);
    if (!w) throw new Error(`Wallpaper '${String(wallpaperId)}' is not in the library`);
    return w;
  };

  /** Cancel every in-flight download and emit its terminal progress BEFORE
   *  clearing the registry, mirroring the Rust outer handler: a requested
   *  cancellation fails the download command with "Download cancelled.",
   *  which the handler reports as 0% `cancelled` progress with no error
   *  detail. An updater-shutdown abort never requests the cancel signal:
   *  a Steam-source sidecar task abort instead fails with the generic
   *  "Steam task was cancelled", reported as 0% `error` progress carrying
   *  that detail (a GGNetwork-source download still reports the cancelled
   *  state via its token poll). Scheduled steps then no-op on the cleared
   *  registry. */
  const cancelActiveDownloads = (shutdownAbort: boolean): void => {
    for (const [workshopId, record] of activeDownloads) {
      record.cancelled = true;
      const title = previewFor(workshopId).title;
      if (shutdownAbort && record.steamSource) {
        emitEvent('steam-download://progress', {
          workshopId,
          title,
          progressPercent: 0,
          state: 'error',
          error: 'Steam task was cancelled',
        });
      } else {
        emitEvent('steam-download://progress', {
          workshopId,
          title,
          progressPercent: 0,
          state: 'cancelled',
        });
      }
    }
    activeDownloads.clear();
  };

  /** The Rust `application_exe_for_db` gate: fingerprint/trust commands only work for
   *  a library wallpaper whose type is `application`. */
  const applicationWallpaperFor = (id: string): WallpaperItem => {
    const w = resolveWallpaperByTrimmedId(id);
    if (!w) throw new Error(`Wallpaper '${id}' is not in the library`);
    if (w.type !== 'application') throw new Error(`Wallpaper '${id}' is not an Application wallpaper`);
    return w;
  };

  const playlistItemAllowed = (playlist: Playlist, item: Playlist['items'][number]): boolean =>
    playlist.mode === 'photos_only' ? item.kind !== 'workshop'
      : playlist.mode === 'workshop_only' ? item.kind === 'workshop'
        : true;

  const playlistItemPlayable = (item: Playlist['items'][number]): boolean => {
    if (item.kind !== 'workshop') return true;
    const w = resolveWallpaperByTrimmedId(item.wallpaperId);
    // The mock platform is mac-shaped: Windows-only items are never playable here
    // (backend `workshop_playable` OS-support check), so playlists skip them.
    return !!w && !w.windowsOnly && (w.type !== 'application' || isApplicationTrustedNow(w));
  };

  const firstPlayablePlaylistIndex = (playlist: Playlist): number =>
    playlist.items.findIndex((item) => playlistItemAllowed(playlist, item) && playlistItemPlayable(item));

  /** Backend `show_photo` orientation gate for reusing the on-screen photo: with
   *  mismatched-orientation skipping on, a current photo in the other orientation
   *  does not match the display (unknown dimensions pass, like rotation's filter). */
  const photoMatchesMonitorOrientation = (photo: PhotoItem | null, monitorId: string): boolean => {
    if (!photo) return false;
    if (!settings.skipMismatchedOrientation) return true;
    if (photo.width === null || photo.height === null) return true;
    const monitor = monitors.find((m) => m.monitorId === monitorId);
    return !monitor || (photo.height > photo.width) === monitor.isPortrait;
  };

  /** The previous non-Photo runtime `show_photo`'s rollback selects when a
   *  draw fails (Rust `previous_before_rotate`, captured BEFORE the rotate
   *  attempt): a pinned runtime on the target itself wins (its own
   *  Web/Video/Application is this display's previous wallpaper); otherwise
   *  the routed entry's non-Photo/None runtime, then the target's own.
   *  `null` when every relevant entry is Photo/None (no rollback — an empty
   *  Photo{None} change succeeds instead). */
  const previousNonPhotoRuntime = (monitorId: string, landedId: string): MonitorInfo | null => {
    const requested = monitors.find((m) => m.monitorId === monitorId);
    if (requested && isNativePinnedMonitor(requested)) return requested;
    const isNonPhoto = (m: MonitorInfo | undefined): m is MonitorInfo =>
      !!m && (m.activeWallpaperId !== null || m.activeSource.kind === 'workshop');
    const landed = monitors.find((m) => m.monitorId === landedId);
    if (isNonPhoto(landed)) return landed;
    if (isNonPhoto(requested)) return requested;
    return null;
  };

  /** Backend `transition_for(source)`: a playlist source with its own
   *  transition reports THAT transition over the global setting (the
   *  workshop branch of `showPlaylistItem` already mirrors this); every
   *  other source reports the global one. */
  const transitionForSource = (source: WallpaperSource): string =>
    source.kind === 'playlist'
      ? findPlaylistByTrimmedId(source.playlistId)?.transition?.type ?? settings.transitionType
      : settings.transitionType;

  /** Mirror backend `show_photo` (draw_new=false) for a display whose source is
   *  already set: reuse a matching current photo, else draw one (which emits).
   *  On draw failure Rust does NOT swallow unconditionally: with a current
   *  photo fallback it re-shows that photo and succeeds; with a previous
   *  Scene/pinned runtime and no current fallback it persists the rollback
   *  source for the requested monitor and the ERROR surfaces; only with no
   *  previous runtime does an empty Photo{None} change succeed. Always emits
   *  `wallpaper://changed` like the apply paths do, plus
   *  `wallpaper://loaded` only when a photo actually presents (the empty
   *  Photo{None} change emits changed only, like Rust — nothing loaded),
   *  except on the rollback-and-throw path, which emits nothing. */
  const drawPhotoForMonitor = (monitorId: string, previousBeforeRewrite?: MonitorInfo | null): PhotoItem | null => {
    const source = monitors.find((m) => m.monitorId === monitorId)?.activeSource ?? ({ kind: 'photo_api' } as WallpaperSource);
    // The current-photo assignment keys on the REQUESTED monitor (Rust
    // `current_photo_by_monitor[monitor_id]`); the drawn runtime installs
    // on the routed entry.
    const landedId = routedApplyId(monitorId, true);
    const current = currentPhotoForMonitor(monitorId);
    const transitionUsed = transitionForSource(source);
    if (photoMatchesMonitorOrientation(current, monitorId)) {
      emitEvent('wallpaper://changed', { monitorId, source: safeClone(source), currentItem: safeClone(current), transitionUsed });
      clearEmptyPhotoRuntime(landedId);
      emitLoadedForPresenting(landedId, null);
      return current;
    }
    // Captured BEFORE the rotate attempt (a failed rotate rewrites host
    // source fields; re-reading afterwards could rollback to those). A
    // caller that already rewrote the entries to the incoming source
    // (a playlist photo item) passes the runtime captured BEFORE that
    // rewrite — the post-rewrite entries no longer carry the evidence.
    const previous = previousBeforeRewrite !== undefined
      ? previousBeforeRewrite
      : previousNonPhotoRuntime(monitorId, landedId);
    try {
      // `rotate` already emits changed + loaded for the drawn photo.
      const shown = rotate(monitorId, true);
      return shown;
    } catch (error) {
      if (current) {
        // `current_any` fallback: re-show the previous assigned photo (any
        // orientation) and succeed.
        emitEvent('wallpaper://changed', { monitorId, source: safeClone(source), currentItem: safeClone(current), transitionUsed });
        clearEmptyPhotoRuntime(landedId);
        emitLoadedForPresenting(landedId, null);
        return current;
      }
      if (previous) {
        // Rollback: persist the previous runtime's source for the REQUESTED
        // monitor (Rust `set_monitor_source(monitor_id, previous.source)`)
        // and surface the draw error instead of succeeding empty over a
        // Scene/pinned wallpaper the display is still showing.
        monitors = monitors.map((m) => (m.monitorId === monitorId
          ? { ...m, activeSource: previous.activeSource, activeWallpaperId: previous.activeWallpaperId } : m));
        // The previous (non-Photo) runtime still stands on the drawn entry:
        // not an empty Photo runtime.
        clearEmptyPhotoRuntimes(landedId, monitorId);
        throw error;
      }
      // Empty Photo{None}: changed only — nothing presented, so no loaded.
      // Installs the empty host runtime on the landed entry.
      markEmptyPhotoRuntime(landedId);
      emitEvent('wallpaper://changed', { monitorId, source: safeClone(source), currentItem: null, transitionUsed });
      return null;
    }
  };

  /** Show playlist item `index` on a monitor. A photo item draws a fresh photo only when advancing.
   *  `monitorId` is the LOGICAL (requested) monitor, like every Rust
   *  `show_playlist_item` caller: the playlist position and the
   *  `wallpaper://changed` payload key on it, while a GPU (photo/Scene)
   *  item's runtime lands on the routed span-source entry — and the
   *  applied playlist source is recorded on BOTH the requested entry
   *  (Rust persisted source) and the landed entry. */
  const showPlaylistItem = (monitorId: string, playlist: Playlist, index: number, drawPhoto: boolean) => {
    const item = playlist.items[index];
    const source: WallpaperSource = { kind: 'playlist', playlistId: playlist.playlistId };
    const incomingGpu = item.kind === 'photo_api_draw'
      || (item.kind === 'workshop' && resolveWallpaperByTrimmedId(item.wallpaperId)?.type === 'scene');
    const landedId = routedApplyId(monitorId, incomingGpu);
    // The playlist position before this show: an advancing show whose
    // draw fails over a previous non-Photo runtime never persists its
    // advance (Rust defers the position to the scheduler outcome), so
    // the advance path restores this entry on failure.
    const playlistIndexBeforeShow = playlistIndexByMonitor.get(monitorId);
    // Restore the pre-show position: a FAILED show (a missing Workshop
    // item, a failed apply-path draw) must leave the stored position
    // unsaved instead of advancing it past the item that never showed.
    const restorePlaylistIndexBeforeShow = (): void => {
      if (playlistIndexBeforeShow === undefined) playlistIndexByMonitor.delete(monitorId);
      else playlistIndexByMonitor.set(monitorId, playlistIndexBeforeShow);
    };
    // Pinned guard BEFORE any entry rewrite (and before the playlist
    // position records): a photo item on a pinned secondary would rewrite
    // both entries to playlist/null first, destroying the pinned evidence
    // `rotate`'s guard keys on, then draw onto the span source. Refuse
    // like Rust (`show_photo` surfaces the rotate refusal) with every
    // entry untouched.
    if (item.kind !== 'workshop') {
      const refusal = pinnedDrawRefusal(monitorId, landedId);
      if (refusal) {
        // Advance (`playback_next`): Rust's forced-Next only QUEUES the
        // advance and returns Ok — the scheduler's later show fails on
        // the pinned guard silently, with the deferred position never
        // persisted. Mirror that observable shape: Ok no-op here, every
        // entry and the stored position untouched, nothing emitted.
        // Apply path: the refusal surfaces as an error (above).
        if (drawPhoto) return null;
        throw new Error(refusal);
      }
    }
    playlistIndexByMonitor.set(monitorId, { playlistId: playlist.playlistId, index });
    if (item.kind === 'workshop') {
      let wallpaper: ReturnType<typeof findWallpaper>;
      try {
        wallpaper = findWallpaper(item.wallpaperId);
      } catch (error) {
        // Failed show: the position recorded above must not persist.
        restorePlaylistIndexBeforeShow();
        throw error;
      }
      const canonicalWallpaperId = wallpaper.wallpaperId;
      // A Workshop item replaces the photo runtime: no photo is on screen any more.
      // The assignment retired/cleared is the REQUESTED monitor's carrier
      // row (Rust clears the logical monitor's assignment), never the
      // routed span-source entry's — the source keeps its own assignment.
      retireDisplayPhoto(monitorId);
      currentByMonitor = { ...currentByMonitor, [monitorId]: null };
      // Span routing to a pinned target: a Scene install routes to the span
      // source ONLY — the pinned target's own entry (its Web/Video/
      // Application runtime) stays intact, and it presents nothing new, so
      // it receives no spurious `wallpaper://loaded` for this install
      // (`emitLoadedForPresenting` excludes pinned displays once their
      // entry was not rewritten over).
      const requestedEntry = monitors.find((m) => m.monitorId === monitorId);
      const requestedPinned = landedId !== monitorId && !!requestedEntry && isNativePinnedMonitor(requestedEntry);
      stashClobberedSpanSource(landedId, monitorId, { activeSource: source, activeWallpaperId: canonicalWallpaperId });
      monitors = monitors.map((m) => (m.monitorId === landedId || (m.monitorId === monitorId && !requestedPinned)
        ? { ...m, activeSource: source, activeWallpaperId: canonicalWallpaperId } : m));
      clearEmptyPhotoRuntimes(landedId, monitorId);
      // Rust `show_library_wallpaper` uses `transition_for`, which prefers the
      // playlist's OWN transition when it has one over the global setting.
      // The changed payload carries the LOGICAL monitor id (the apply
      // target), never the routed source entry it installed on.
      emitEvent('wallpaper://changed', { monitorId, source: safeClone(source), currentItem: safeClone(resolveWallpaperForRead(wallpaper)), transitionUsed: playlist.transition?.type ?? settings.transitionType });
      emitLoadedForPresenting(landedId, canonicalWallpaperId);
      noteSpanUnsupportedInstall(monitorId, canonicalWallpaperId);
      return wallpaper;
    }
    // Capture the previous non-Photo runtime and BOTH entries about to be
    // rewritten BEFORE the rewrite below destroys that evidence (Rust
    // `previous_before_rotate`): a failed draw rolls back to them instead
    // of succeeding empty over the Scene/pinned wallpaper still on screen.
    const previousBeforeRewrite = previousNonPhotoRuntime(monitorId, landedId);
    const entriesBeforeRewrite = new Map(
      [...new Set([monitorId, landedId])].flatMap((id) => {
        const entry = monitors.find((m) => m.monitorId === id);
        return entry ? [[id, { activeSource: entry.activeSource, activeWallpaperId: entry.activeWallpaperId }] as const] : [];
      }),
    );
    const restoreEntriesBeforeRewrite = () => {
      monitors = monitors.map((m) => {
        const snapshot = entriesBeforeRewrite.get(m.monitorId);
        return snapshot ? { ...m, activeSource: snapshot.activeSource, activeWallpaperId: snapshot.activeWallpaperId } : m;
      });
    };
    stashClobberedSpanSource(landedId, monitorId, { activeSource: source, activeWallpaperId: null });
    monitors = monitors.map((m) => (m.monitorId === monitorId || m.monitorId === landedId
      ? { ...m, activeSource: source, activeWallpaperId: null } : m));
    if (drawPhoto) {
      try {
        return rotate(monitorId, true);
      } catch {
        if (previousBeforeRewrite) {
          // Advance failed over a previous wallpaper still on screen:
          // keep that wallpaper (entries restored, nothing emitted —
          // the display never changed) and leave the playlist position
          // UNSAVED, so the advance retries the same item next time.
          // The forced-Next caller still sees Ok (queued advance).
          restoreEntriesBeforeRewrite();
          clearEmptyPhotoRuntimes(landedId, monitorId);
          if (playlistIndexBeforeShow === undefined) playlistIndexByMonitor.delete(monitorId);
          else playlistIndexByMonitor.set(monitorId, playlistIndexBeforeShow);
          return currentPhotoForMonitor(monitorId);
        }
        // No drawable photo: Rust's forced-Next simulation queues the
        // advance and returns Ok — the scheduler's show then falls back
        // to the previous photo (or an empty Photo{None} change) instead
        // of throwing. Mirror that here: never throw out of a photo-draw
        // advance, emit the prev/empty fallback change.
        const prev = currentPhotoForMonitor(monitorId);
        if (prev) clearEmptyPhotoRuntime(landedId);
        else markEmptyPhotoRuntime(landedId);
        emitEvent('wallpaper://changed', { monitorId, source: safeClone(source), currentItem: safeClone(prev), transitionUsed: playlist.transition?.type ?? settings.transitionType });
        // Loaded only when a photo actually presents; the empty
        // Photo{None} fallback is a changed-only change.
        if (prev) emitLoadedForPresenting(landedId, null);
        return prev;
      }
    }
    // Re-applying a photo item reuses the current photo only when it matches the
    // display orientation; otherwise `show_photo` draws a new one (see helper,
    // with the pre-rewrite previous runtime for its rollback). A rolled-back
    // failure restores EVERY entry this rewrite overwrote, then surfaces.
    try {
      return drawPhotoForMonitor(monitorId, previousBeforeRewrite);
    } catch (error) {
      restoreEntriesBeforeRewrite();
      // Failed apply: the position recorded at show entry must not persist.
      restorePlaylistIndexBeforeShow();
      throw error;
    }
  };

  /**
   * Parse an accelerator to a canonical `Mods+Key` string (or null when empty =
   * disabled), mirroring the backend exactly: `controls.rs::parse_accelerator`
   * over Tauri's `Shortcut` parser (`global-hotkey::parse_hotkey`/`parse_key`).
   * Modifiers must precede the single key; the accepted modifier aliases and key
   * names are exactly the backend's tables (no `Meta`/`Return`/`Del`/`Plus`, no
   * F25+, no arbitrary punctuation; `CommandOrCtrl`/`KeyA`/`Digit5`/`Comma`/
   * `Backslash`/`Num5`/`PauseBreak` are valid). Modifier-less and Shift-only
   * shortcuts are rejected unless the key is a bare-ok F-key or media/volume key.
   * The mock platform is mac-shaped, so `CmdOrCtrl` canonicalizes to `Cmd` and the
   * Windows-only Ctrl+Alt/AltGr rule does not apply here.
   */
  const canonicalAccelerator = (raw: string): string | null => {
    // Backend `parse_accelerator` uses Rust `trim()` (NEL trims, FEFF does not),
    // as do the per-token trims in the Shortcut parser — not JS `trim()`.
    const trimmed = rustTrim(raw);
    if (!trimmed) return null;
    if ([...trimmed].length > 64) throw new Error('Shortcut is too long (64 characters maximum)');
    const keyByUpperName: Record<string, string> = {
      BACKQUOTE: 'Backquote', '`': 'Backquote',
      BACKSLASH: 'Backslash', '\\': 'Backslash',
      BRACKETLEFT: 'BracketLeft', '[': 'BracketLeft',
      BRACKETRIGHT: 'BracketRight', ']': 'BracketRight',
      PAUSE: 'Pause', PAUSEBREAK: 'Pause',
      COMMA: 'Comma', ',': 'Comma',
      EQUAL: 'Equal', '=': 'Equal',
      MINUS: 'Minus', '-': 'Minus',
      PERIOD: 'Period', '.': 'Period',
      QUOTE: 'Quote', "'": 'Quote',
      SEMICOLON: 'Semicolon', ';': 'Semicolon',
      SLASH: 'Slash', '/': 'Slash',
      BACKSPACE: 'Backspace', CAPSLOCK: 'CapsLock', ENTER: 'Enter', SPACE: 'Space',
      TAB: 'Tab', DELETE: 'Delete', END: 'End', HOME: 'Home', INSERT: 'Insert',
      PAGEDOWN: 'PageDown', PAGEUP: 'PageUp', PRINTSCREEN: 'PrintScreen', SCROLLLOCK: 'ScrollLock',
      ARROWDOWN: 'ArrowDown', DOWN: 'ArrowDown', ARROWLEFT: 'ArrowLeft', LEFT: 'ArrowLeft',
      ARROWRIGHT: 'ArrowRight', RIGHT: 'ArrowRight', ARROWUP: 'ArrowUp', UP: 'ArrowUp',
      NUMLOCK: 'NumLock',
      NUMPADADD: 'NumpadAdd', NUMADD: 'NumpadAdd', NUMPADPLUS: 'NumpadAdd', NUMPLUS: 'NumpadAdd',
      NUMPADDECIMAL: 'NumpadDecimal', NUMDECIMAL: 'NumpadDecimal',
      NUMPADDIVIDE: 'NumpadDivide', NUMDIVIDE: 'NumpadDivide',
      NUMPADENTER: 'NumpadEnter', NUMENTER: 'NumpadEnter',
      NUMPADEQUAL: 'NumpadEqual', NUMEQUAL: 'NumpadEqual',
      NUMPADMULTIPLY: 'NumpadMultiply', NUMMULTIPLY: 'NumpadMultiply',
      NUMPADSUBTRACT: 'NumpadSubtract', NUMSUBTRACT: 'NumpadSubtract',
      ESCAPE: 'Escape', ESC: 'Escape',
      AUDIOVOLUMEDOWN: 'AudioVolumeDown', VOLUMEDOWN: 'AudioVolumeDown',
      AUDIOVOLUMEUP: 'AudioVolumeUp', VOLUMEUP: 'AudioVolumeUp',
      AUDIOVOLUMEMUTE: 'AudioVolumeMute', VOLUMEMUTE: 'AudioVolumeMute',
      MEDIAPLAY: 'MediaPlay', MEDIAPAUSE: 'MediaPause', MEDIAPLAYPAUSE: 'MediaPlayPause',
      MEDIASTOP: 'MediaStop', MEDIATRACKNEXT: 'MediaTrackNext',
      MEDIATRACKPREV: 'MediaTrackPrevious', MEDIATRACKPREVIOUS: 'MediaTrackPrevious',
    };
    for (const letter of 'ABCDEFGHIJKLMNOPQRSTUVWXYZ') {
      keyByUpperName[`KEY${letter}`] = `Key${letter}`;
      keyByUpperName[letter] = `Key${letter}`;
    }
    for (let digit = 0; digit <= 9; digit += 1) {
      keyByUpperName[`DIGIT${digit}`] = `Digit${digit}`;
      keyByUpperName[String(digit)] = `Digit${digit}`;
      keyByUpperName[`NUMPAD${digit}`] = `Numpad${digit}`;
      keyByUpperName[`NUM${digit}`] = `Numpad${digit}`;
    }
    for (let f = 1; f <= 24; f += 1) keyByUpperName[`F${f}`] = `F${f}`;
    const parseKey = (token: string): string => {
      // Own-only lookup: prototype members must never resolve as shortcut keys.
      const upper = token.toUpperCase();
      const hit = Object.hasOwn(keyByUpperName, upper) ? keyByUpperName[upper] : undefined;
      if (!hit) throw new Error(`'${raw}' is not a valid shortcut`);
      return hit;
    };
    const modifiers = new Set<string>();
    let key: string | null = null;
    const tokens = trimmed.split('+');
    if (tokens.length === 1) {
      key = parseKey(tokens[0]);
    } else {
      for (const rawToken of tokens) {
        const token = rustTrim(rawToken);
        if (!token) throw new Error(`'${raw}' is not a valid shortcut`);
        if (key !== null) throw new Error(`'${raw}' is not a valid shortcut`);
        switch (token.toUpperCase()) {
          case 'OPTION': case 'ALT': modifiers.add('alt'); break;
          case 'CONTROL': case 'CTRL': modifiers.add('ctrl'); break;
          case 'COMMAND': case 'CMD': case 'SUPER': modifiers.add('cmd'); break;
          case 'SHIFT': modifiers.add('shift'); break;
          case 'COMMANDORCONTROL': case 'COMMANDORCTRL': case 'CMDORCTRL': case 'CMDORCONTROL':
            modifiers.add('cmd'); break; // mac-shaped mock
          default: key = parseKey(token);
        }
      }
    }
    if (key === null) throw new Error(`'${raw}' is not a valid shortcut`);
    const bareOk = /^F([1-9]|[12]\d|3[0-5])$/.test(key) || /^(Media|Audio)/.test(key);
    const onlyShiftOrNone = modifiers.size === 0 || (modifiers.size === 1 && modifiers.has('shift'));
    if (onlyShiftOrNone && !bareOk) {
      throw new Error(`'${raw}' is not a valid shortcut: it needs a Ctrl, Alt or Cmd modifier`);
    }
    const ordered = ['ctrl', 'alt', 'shift', 'cmd'].filter((m) => modifiers.has(m));
    return [...ordered, key].join('+');
  };

  /** Mirror of the backend `sanitize_settings` normalization. */
  const sanitizeMockSettings = (input: AppSettings): AppSettings => {
    const s = { ...input };
    if (s.rotationIntervalSeconds !== 0) {
      s.rotationIntervalSeconds = Math.min(24 * 3600, Math.max(5 * 60, s.rotationIntervalSeconds));
    }
    s.maxPhotoCacheBytes = Math.min(10 * 1024 * MB, Math.max(100 * MB, s.maxPhotoCacheBytes));
    // f32 semantics: a finite JS number below f32::MAX + 0.5 ULP rounds to a
    // finite f32 in Rust (3.4028234663852886e38 + 2^103) and clamps; only beyond
    // that boundary does it read as non-finite and fall back to the 1.2 default.
    // Stored as Rust f32: the value rounds to f32 on deserialize and clamps
    // between the f32 bounds (0.3f32..=3.0f32, default 1.2f32).
    s.transitionDurationSeconds = Number.isFinite(s.transitionDurationSeconds)
      && Math.abs(s.transitionDurationSeconds) < F32_MAX_ROUNDING_BOUNDARY
      ? Math.min(3, Math.max(Math.fround(0.3), Math.fround(s.transitionDurationSeconds))) : Math.fround(1.2);
    // Enum strings are Rust-trimmed BEFORE matching and the trimmed
    // (canonical) spelling is what persists (backend `sanitize_settings`):
    // a padded `" fill "` validates as `fill` and stores `fill`, instead
    // of falling back to the default or round-tripping its padding.
    const trimmedEnum = (value: unknown): unknown => (typeof value === 'string' ? rustTrim(value) : value);
    s.defaultFitMode = trimmedEnum(s.defaultFitMode) as AppSettings['defaultFitMode'];
    if (!['fill', 'fit_blur', 'fit_black', 'stretch'].includes(s.defaultFitMode)) s.defaultFitMode = 'fill';
    // Legacy spellings canonicalize (backend `sanitize_settings`): they are
    // accepted by the renderer parser but never kept as stored values.
    s.transitionType = trimmedEnum(s.transitionType) as AppSettings['transitionType'];
    if (s.transitionType === 'smooth_crossfade') s.transitionType = 'crossfade';
    else if (s.transitionType === 'liquid_glass_morph') s.transitionType = 'liquid_glass';
    if (!['crossfade', 'blur_dissolve', 'liquid_glass'].includes(s.transitionType)) {
      s.transitionType = 'liquid_glass';
    }
    if (typeof s.fpsCap === 'string' && rustTrim(s.fpsCap) === 'display_native') {
      s.fpsCap = 'display_native';
    } else if (s.fpsCap !== 'display_native' && ![30, 60, 120].includes(s.fpsCap)) s.fpsCap = 60;
    // Backend `sanitize_settings` (state.rs): `trim().chars().take(64)` —
    // code points, not UTF-16 units, so an astral character counts once.
    s.nextHotkey = [...rustTrim(s.nextHotkey)].slice(0, 64).join('');
    s.pauseHotkey = [...rustTrim(s.pauseHotkey)].slice(0, 64).join('');
    s.qualityPreset = trimmedEnum(s.qualityPreset) as AppSettings['qualityPreset'];
    if (!['low', 'medium', 'high', 'ultra'].includes(s.qualityPreset)) s.qualityPreset = 'high';
    // Legacy "continue" canonicalizes to continue_playing (backend sanitize_settings).
    s.batteryPolicy = trimmedEnum(s.batteryPolicy) as AppSettings['batteryPolicy'];
    if ((s.batteryPolicy as string) === 'continue') {
      s.batteryPolicy = 'continue_playing';
    } else if (!['continue_playing', 'pause_animations', 'switch_to_photo'].includes(s.batteryPolicy)) {
      s.batteryPolicy = 'pause_animations';
    }
    s.multiMonitorMode = trimmedEnum(s.multiMonitorMode) as AppSettings['multiMonitorMode'];
    if (!['independent', 'span', 'clone'].includes(s.multiMonitorMode)) s.multiMonitorMode = 'independent';
    if (s.photoDownloadsPerDay != null && s.photoDownloadsPerDay > 0) {
      s.photoDownloadsPerDay = Math.min(50, s.photoDownloadsPerDay);
    }
    // Backend `sanitize_settings` trims `render_gpu` before matching: the
    // keywords are matched on the trimmed spelling (persisted trimmed),
    // and for `adapter:<name>` the NAME is trimmed before the 200-char
    // cap, with the trimmed name persisted (`adapter:<trimmed>`). Only an
    // invalid value resets to `auto`.
    const gpu = typeof s.renderGpu === 'string' ? rustTrim(s.renderGpu) : s.renderGpu;
    const adapterName = typeof gpu === 'string' && gpu.startsWith('adapter:')
      ? rustTrim(gpu.slice('adapter:'.length)) : null;
    const gpuValid = ['auto', 'integrated', 'dedicated'].includes(gpu as string)
      || (adapterName !== null && adapterName.length > 0 && [...adapterName].length <= 200);
    if (!gpuValid) s.renderGpu = 'auto';
    else s.renderGpu = adapterName !== null ? `adapter:${adapterName}` : (gpu as AppSettings['renderGpu']);
    if (s.photoSchemeColor != null) {
      // Backend `PhotoSchemeColor::parse().to_setting()`: Rust-trim, case-fold
      // "auto", and a bare or #-prefixed 6-digit hex becomes lowercase #rrggbb;
      // anything else (incl. empty) is Unchanged ('').
      const raw = rustTrim(s.photoSchemeColor);
      if (/^auto$/i.test(raw)) {
        s.photoSchemeColor = 'auto';
      } else {
        const hex = raw.startsWith('#') ? raw.slice(1) : raw;
        s.photoSchemeColor = /^[0-9a-fA-F]{6}$/.test(hex) ? `#${hex.toLowerCase()}` : '';
      }
    }
    if (s.photoCaptionByMonitor) {
      // Mirror backend sanitize + the capped deserializer in sorted
      // raw-key (Value BTreeMap) order: Rust-trim each key first, then drop
      // keys that are blank after trimming, overlong (>256 code points
      // after trimming) or carrying a control character (C0/C1:
      // U+0000–U+001F and U+007F–U+009F only, Rust `char::is_control`)
      // after trimming. Trimmed duplicates dedupe first-wins — and the 64
      // cap counts DISTINCT valid trimmed keys in that order. Missing
      // caption parts default to false.
      const byTrimmedKey = new Map<string, { time: boolean; album: boolean; exif: boolean }>();
      // Backend `settings_update` merges through a `serde_json::Value`
      // BTreeMap (sorted RAW keys), and the deserializer caps/dedupes in
      // that order — simulate it by iterating raw keys sorted by code
      // point, never JS insertion/wire order.
      const sortedCaptionEntries = [...Object.entries(s.photoCaptionByMonitor)]
        .sort(([a], [b]) => compareCodePoints(a, b));
      for (const [k, parts] of sortedCaptionEntries) {
        const trimmedKey = rustTrim(k);
        if (!trimmedKey || [...trimmedKey].length > 256 || /[\u0000-\u001f\u007f-\u009f]/.test(trimmedKey)) continue;
        if (!byTrimmedKey.has(trimmedKey)) byTrimmedKey.set(trimmedKey, {
          time: parts?.time === true,
          album: parts?.album === true,
          exif: parts?.exif === true,
        });
      }
      s.photoCaptionByMonitor = Object.fromEntries([...byTrimmedKey.entries()].slice(0, 64));
    }
    return s;
  };

  /** Backend `UniversalAdjustments::sanitized()` over the serde shape: clamp every
   *  numeric field to its documented range. Serde parity for wrong-typed fields:
   *  a *present* field with the wrong type (string numbers, non-bool `muted`,
   *  unknown `fitMode`, null/non-finite numbers) fails deserialization of the
   *  whole command, so it REJECTS here instead of coercing to a default.
   *  Missing fields take the serde defaults (which `sanitized()` then clamps). */
  const sanitizeAdjustments = (input: unknown): UniversalAdjustments => {
    // The adjustments ARGUMENT itself is a required serde struct: missing, null
    // or a non-object fails deserialization, so reject here (the caller
    // validates before any mutation, leaving the stored adjustments untouched)
    // instead of silently falling back to all-default adjustments.
    // Serde seq form is ACCEPTED: an array maps fields in struct order
    // (volume, muted, audioSensitivity, playbackSpeed, fitMode, zoom, offsetX,
    // offsetY, brightness, contrast, saturation, hueShift), missing trailing
    // fields take the serde defaults — so `[]` is all-defaults. JSON semantics:
    // an explicit undefined/hole inside the array length serializes as null and
    // rejects like a wrong-typed field, hence the null conversion below.
    if (!input || typeof input !== 'object') {
      throw new Error('Invalid adjustments: adjustments must be an object');
    }
    // Serde seq arity: extra elements beyond the 12 struct fields reject,
    // like the caption-parts seq handler — never silently dropped. The seq
    // length is captured ONCE: a per-read-varying length getter must not
    // pair the arity verdict with a different bound in the field map below.
    const inputIsArray = Array.isArray(input);
    const seqLength = inputIsArray ? input.length : 0;
    if (inputIsArray && seqLength > 12) {
      throw new Error('Invalid adjustments: adjustments must have at most 12 fields');
    }
    const raw: Record<string, unknown> = inputIsArray
      ? Object.fromEntries(
        (['volume', 'muted', 'audioSensitivity', 'playbackSpeed', 'fitMode', 'zoom',
          'offsetX', 'offsetY', 'brightness', 'contrast', 'saturation', 'hueShift'] as const)
          .map((key, index) => [key, index < seqLength ? (input[index] ?? null) : undefined] as const)
          .filter(([, value]) => value !== undefined),
      )
      // Map form: JSON-drop snapshot (own keys only; function/symbol fields
      // drop like missing ones instead of rejecting as wrong-typed).
      : jsonObjectSnapshot(input as Record<string, unknown>);
    const numericField = (key: string, fallback: number): number => {
      const value = raw[key];
      if (value === undefined) return fallback;
      if (typeof value !== 'number' || !Number.isFinite(value)) {
        throw new Error(`Invalid adjustments: ${key} must be a number`);
      }
      // A finite JS number at/beyond the f32 rounding boundary (f32::MAX + 2^103)
      // deserializes as a non-finite f32 in Rust, so `sanitized()` resets it to the
      // per-field default instead of clamping it to the bound. Below the boundary
      // it rounds to a finite f32 and clamps.
      if (Math.abs(value) >= F32_MAX_ROUNDING_BOUNDARY) return fallback;
      // Every numeric field is a Rust f32: deserialize rounds to f32 first,
      // then `sanitized()` clamps between the f32 bounds.
      return Math.fround(value);
    };
    const clampOr = (value: number, min: number, max: number): number =>
      Math.min(Math.fround(max), Math.max(Math.fround(min), Math.fround(value)));
    if (raw.muted !== undefined && typeof raw.muted !== 'boolean') {
      throw new Error('Invalid adjustments: muted must be a boolean');
    }
    const fitModes = ['fill', 'fit_blur', 'fit_black', 'stretch'];
    // `fit_mode: IpcFitMode` is an externally-tagged unit enum: string form
    // or the single-key map form `{"fill": null}`; other contents reject.
    const fitModeValue = raw.fitMode === undefined ? 'fill' : unitEnumVariant(raw.fitMode, fitModes);
    if (!fitModeValue) {
      throw new Error('Invalid adjustments: unknown fitMode');
    }
    const fitMode = fitModeValue as UniversalAdjustments['fitMode'];
    return {
      volume: clampOr(numericField('volume', 1), 0, 1),
      muted: raw.muted === true,
      audioSensitivity: clampOr(numericField('audioSensitivity', 1), 0, 5),
      playbackSpeed: clampOr(numericField('playbackSpeed', 1), 0.1, 2),
      fitMode,
      zoom: clampOr(numericField('zoom', 1), 0.5, 2),
      offsetX: clampOr(numericField('offsetX', 0), -1, 1),
      offsetY: clampOr(numericField('offsetY', 0), -1, 1),
      brightness: clampOr(numericField('brightness', 0), -0.5, 0.5),
      contrast: clampOr(numericField('contrast', 1), 0.5, 2),
      saturation: clampOr(numericField('saturation', 1), 0, 2),
      hueShift: clampOr(numericField('hueShift', 0), -Math.PI, Math.PI),
    };
  };

  /** The mock's catalog walk through the limiter, like the Rust
   *  `fetch_full_catalog_limited`: every PAGE acquires budget
   *  (`try_acquire` per page) before its fetch, so this single-page mock
   *  catalog spends exactly 1 request — and a zero-budget refusal surfaces
   *  the catalog error (`PhotoApiError::RateLimited`, HTTP 429), NOT the
   *  `photo_add_album` budget message. The acquire is recorded when the
   *  page fetch is issued, like Rust's per-page accounting. */
  const fetchMockCatalogLimited = (): PublicCatalogAlbum[] => {
    assertRateLimitBudget('rate limited by server (HTTP 429)');
    recordRateLimitRequest();
    // Deep clone: the `photo_fetch_public_catalog` result must never alias
    // (and let callers mutate) the live catalog rows.
    return safeClone(catalog);
  };

  const handlers: Record<Exclude<IpcCommand, ExtraCommand>, (args: Args) => unknown> = {
    // --- Photo API & Cache ---
    photo_get_status: () => photoStatus(),
    photo_fetch_public_catalog: () => {
      // Backend parity: the catalog walk runs through the limiter (one
      // `try_acquire` per page; this mock's catalog is a single page =
      // 1 request) and rejects at zero budget with the catalog error.
      // Recorded per page inside the walk, before the status emit below
      // (the backend records before `remember_album_titles`/emit too).
      const albums = fetchMockCatalogLimited();
      // Backend parity: `photo_fetch_public_catalog` runs
      // `remember_album_titles`, which stores the catalog titles and then
      // UNCONDITIONALLY emits status (`photo.emit_status`) so the frontend's
      // `albumTitles` picks them up — emit here too, after the titles are
      // the ones `photoStatus()` derives from this catalog. (The mock seeds
      // those titles from the start, so the payload is unchanged; the emit
      // itself is the observable backend behavior.)
      emitEvent('photo-queue://updated', photoStatus());
      return albums;
    },
    photo_rotate_next: (args) => {
      // `monitor_id: Option<String>`: a function/symbol value JSON-drops to
      // absent (None = rotate every live Photos-API monitor), never a
      // wrong-typed rejection. A present string then goes through the
      // backend `validate_monitor_id` (Rust-trim blank-check / ≤256 bytes)
      // before the raw-id lookup in `rotate`.
      const monitorId = optionArgValue(args.monitorId);
      // Serde type check BEFORE the updater gate (Rust deserializes the
      // typed argument before the command body — gate included — runs): a
      // wrong-typed monitorId rejects as a type error even after shutdown
      // was requested, never as the shutdown error. The gate still precedes
      // the body's `validate_monitor_id`, like Rust.
      if (monitorId !== undefined && monitorId !== null && typeof monitorId !== 'string') {
        throw new Error('photo_rotate_next: monitorId must be a string');
      }
      ensureNotUpdaterShutdown();
      if (monitorId === undefined || monitorId === null) {
        const targets = monitors.filter((m) => m.activeSource.kind === 'photo_api');
        if (targets.length === 0) throw new Error('No monitor is showing the Photos API source');
        // Rust `rotate_photo_targets` collects per-monitor failures: rotate
        // the rest, and succeed with the LAST applied photo when at least
        // one target applied; only when none applied does the first
        // collected failure surface.
        let shown: PhotoItem | undefined;
        let firstError: unknown;
        let hasError = false;
        // Rust groups targets by routed entry and draws ONCE per group:
        // span siblings sharing the source runtime must not each draw
        // (the last sibling would silently overwrite the earlier draws).
        const drawnRoutedIds = new Set<string>();
        for (const target of targets) {
          const routedId = routedApplyId(target.monitorId, true);
          if (drawnRoutedIds.has(routedId)) continue;
          drawnRoutedIds.add(routedId);
          try {
            shown = rotate(target.monitorId);
          } catch (error) {
            if (!hasError) { firstError = error; hasError = true; }
          }
        }
        if (!shown) throw firstError;
        return shown;
      }
      if (typeof monitorId !== 'string') throw new Error('photo_rotate_next: monitorId must be a string');
      if (!rustTrim(monitorId) || new TextEncoder().encode(monitorId).length > 256) {
        throw new Error('Invalid monitor id');
      }
      // Explicit format-valid ids are accepted even when unconnected (Rust
      // draws onto the requested id and persists the assignment).
      return rotate(monitorId, false, true);
    },
    photo_trigger_refill: () => scheduleActiveFilterRefill(),
    photo_add_album: (args) => {
      if (typeof args.urlOrSlug !== 'string') throw new Error('photo_add_album: urlOrSlug must be a string');
      // Serde parity (`display_name: Option<String>`): missing/null is None, but a
      // present non-string fails deserialization — never String()-coerce it.
      // A function/symbol value JSON-drops to absent (None), like missing.
      const displayName = optionArgValue(args.displayName);
      if (displayName !== undefined && displayName !== null && typeof displayName !== 'string') {
        throw new Error('photo_add_album: displayName must be a string');
      }
      // Backend `parse_album_slug` (see helper): Rust trim set, trailing slashes
      // dropped, slug after the last `/album/` (or last `/`), query/hash cut.
      const slug = parseAlbumSlug(args.urlOrSlug);
      if (!slug) throw new Error('Invalid album URL or slug');
      // Backend parity: `photo_add_album` acquires 1 budget unit for its
      // sample-photo fetch (after slug parsing, BEFORE the fetch) and
      // rejects at zero with the budget message. The acquire is recorded
      // up front — the Rust limiter accounts the attempt before the fetch
      // runs, so a FAILED sample (an unknown slug) still spends its unit.
      assertRateLimitBudget();
      recordRateLimitRequest();
      // The backend proves the album exists (a sample photo for the slug) before saving.
      const known = catalog.find((c) => c.slug === slug);
      if (!known) throw new Error(`Album '${slug}' not found or has no public photos`);
      // Backend parity: after the sample, Rust fetches the catalog through
      // `fetch_full_catalog_limited` (each page acquires budget) and
      // `.ok()`s the result — a zero-budget catalog refusal is a catalog
      // MISS (stored metadata is preserved / slug fallbacks apply), never
      // a failed add. This mock's catalog is a single page, so a
      // successful lookup spends 1 more unit.
      let catalogEntry: PublicCatalogAlbum | undefined;
      try {
        catalogEntry = fetchMockCatalogLimited().find((c) => c.slug === slug);
      } catch {
        catalogEntry = undefined;
      }
      const existingForFallback = savedAlbums.find((a) => a.albumSlug === slug);
      const wantedName = typeof displayName === 'string' ? rustTrim(displayName) : '';
      const created: SavedAlbum = {
        albumSlug: slug,
        // Catalog hit: its title/cover/count. Catalog miss (budget), Rust
        // wire shape (`photo_add_album`): a re-added album preserves its
        // stored cover/count; a NEW album gets the sample photo's image
        // as its cover (the mock's `known.coverImageUrl` stands in for
        // Rust's `sample.image_url`) — or `null` when neither exists —
        // and a `null` imageCount (never absent/`undefined`).
        displayName: wantedName || catalogEntry?.title
          || (catalogEntry === undefined && existingForFallback?.displayName ? existingForFallback.displayName : undefined)
          || slug.replace(/-/g, ' '),
        albumUrl: `https://iantruongphotography.com/album/${slug}`,
        isEnabled: true,
        coverThumbnailUrl: catalogEntry?.coverThumbnailUrl
          ?? (catalogEntry === undefined
            ? (existingForFallback?.coverThumbnailUrl || known.coverImageUrl || null)
            : null),
        imageCount: catalogEntry?.imageCount
          ?? (catalogEntry === undefined ? (existingForFallback?.imageCount ?? null) : null),
        addedAt: Date.now(),
      };
      // Backend upsert `ON CONFLICT(album_slug) DO UPDATE` never touches
      // `added_at`: the stored row keeps its original time (and therefore
      // its position in the added_at-ordered list) on re-add. Rust also
      // RETURNS that stored `added_at` (it re-reads the stored row before
      // returning), so the caller never sees the fresh timestamp `created`
      // carries — mirror it by returning `stored`, not `created`.
      const existingAlbum = savedAlbums.find((a) => a.albumSlug === slug);
      const stored: SavedAlbum = existingAlbum ? { ...created, addedAt: existingAlbum.addedAt } : created;
      savedAlbums = existingAlbum
        ? savedAlbums.map((a) => (a.albumSlug === slug ? stored : a))
        : [...savedAlbums, stored];
      // Backend `photo_add_album` emits status, then — only when the enabled
      // album set changed (a brand-new album, or a re-enabled one: re-adding
      // an already-enabled album leaves the set unchanged) — awaits
      // `photo_trigger_refill`, which tops the queue up and draws photos onto
      // displays left empty, all before the command returns.
      emitEvent('photo-queue://updated', photoStatus());
      if (!existingAlbum || !existingAlbum.isEnabled) {
        runAwaitedActiveFilterRefill();
      }
      return structuredClone(stored);
    },
    // Backend `list_saved_albums`: `ORDER BY added_at, album_slug` (oldest
    // first) — same-millisecond adds order by slug, not insertion order.
    photo_list_albums: () => safeClone([...savedAlbums].sort((a, b) =>
      (a.addedAt - b.addedAt) || (a.albumSlug < b.albumSlug ? -1 : a.albumSlug > b.albumSlug ? 1 : 0))),
    photo_toggle_album: (args) => {
      // Serde parity: `enabled: bool` — a missing/wrong-typed value rejects the
      // whole command before any mutation (no Boolean() coercion).
      if (typeof args.enabled !== 'boolean') throw new Error('photo_toggle_album: enabled must be a boolean');
      if (typeof args.albumSlug !== 'string') throw new Error('photo_toggle_album: albumSlug must be a string');
      // Backend canonicalizes with `parse_album_slug` and errors on invalid/unsaved
      // slugs instead of silently matching nothing verbatim.
      const slug = parseAlbumSlug(args.albumSlug);
      if (!slug) throw new Error('Invalid album slug');
      if (!savedAlbums.some((a) => a.albumSlug === slug)) throw new Error(`Album '${slug}' is not saved`);
      const enabled = args.enabled;
      savedAlbums = savedAlbums.map((a) => (a.albumSlug === slug ? { ...a, isEnabled: enabled } : a));
      runAwaitedActiveFilterRefill();
      return null;
    },
    photo_remove_album: (args) => {
      if (typeof args.albumSlug !== 'string') throw new Error('photo_remove_album: albumSlug must be a string');
      const slug = parseAlbumSlug(args.albumSlug);
      if (!slug) throw new Error('Invalid album slug');
      const existingAlbum = savedAlbums.find((a) => a.albumSlug === slug);
      if (!existingAlbum) throw new Error(`Album '${slug}' is not saved`);
      const wasEnabled = existingAlbum.isEnabled;
      savedAlbums = savedAlbums.filter((a) => a.albumSlug !== slug);
      // Backend `photo_remove_album` emits status, then — when the removed
      // album was enabled (the enabled filter set changed) — awaits
      // `photo_trigger_refill` (queue top-up + draw empty displays) before
      // returning.
      emitEvent('photo-queue://updated', photoStatus());
      if (wasEnabled) {
        runAwaitedActiveFilterRefill();
      }
      return null;
    },
    photo_set_filter: (args) => {
      // Serde parity: `mode: FilterMode` (exact enum spellings, including the
      // externally-tagged unit map form `{"all": null}`) and
      // `featured_only: bool` are required — a bogus/missing mode or a
      // non-boolean featuredOnly rejects BEFORE any state change or refill.
      const mode = unitEnumVariant(args.mode, ['all', 'featured', 'albums']);
      if (!mode) {
        throw new Error(`photo_set_filter: unknown mode '${String(args.mode)}'`);
      }
      if (typeof args.featuredOnly !== 'boolean') {
        throw new Error('photo_set_filter: featuredOnly must be a boolean');
      }
      filterMode = mode as FilterMode;
      featuredOnly = args.featuredOnly;
      runAwaitedActiveFilterRefill();
      return null;
    },
    photo_set_favorite: (args) => {
      // Serde parity: `favorite: bool` — wrong-typed/missing rejects first.
      if (typeof args.favorite !== 'boolean') throw new Error('photo_set_favorite: favorite must be a boolean');
      if (typeof args.photoId !== 'string') throw new Error('photo_set_favorite: photoId must be a string');
      const id = args.photoId;
      const favorite = args.favorite;
      const photo = favorites.get(id) ?? queue.find((p) => p.id === id) ??
        Object.values(currentByMonitor).find((p) => p?.id === id) ?? shownPool.get(id);
      // Backend-style errors: a never-cached id fails loudly instead of silently
      // updating zero rows, and favoriting requires the file present — an evicted
      // (cache-cleared) or blacklisted photo is no longer downloaded, while
      // UNfavoriting one stays allowed.
      if (!photo && !knownPhotoIds.has(id)) throw new Error(`Photo '${id}' is not in the cache`);
      // Backend order: the blacklist check comes before the file-present check.
      if (favorite && blacklistedIds.has(id)) {
        throw new Error(`Photo '${id}' is blacklisted; cannot favorite it`);
      }
      if (favorite && !photo) {
        throw new Error(`Photo '${id}' is not downloaded; cannot favorite it`);
      }
      if (photo && favorite) favorites.set(id, { ...photo, isFavorite: true });
      else favorites.delete(id);
      updatePhoto(id, { isFavorite: favorite });
      emitEvent('photo-queue://updated', photoStatus());
      return null;
    },
    photo_apply_favorite: (args) => {
      // Serde type checks before the updater gate (Rust deserializes both
      // typed arguments before the command body, gate included, runs).
      if (typeof args.photoId !== 'string') throw new Error('photo_apply_favorite: photoId must be a string');
      if (typeof args.monitorId !== 'string') throw new Error('photo_apply_favorite: monitorId must be a string');
      ensureNotUpdaterShutdown();
      const monitorId = args.monitorId;
      // Backend `validate_monitor_id` first (blank/>256 still reject), then
      // the favorite lookup — a format-valid UNCONNECTED id is accepted
      // like Rust (it applies the favorite and persists the assignment
      // INSERT), so there is no connected-display check here.
      if (!rustTrim(monitorId) || new TextEncoder().encode(monitorId).length > 256) {
        throw new Error('Invalid monitor id');
      }
      const photo = favorites.get(args.photoId);
      if (!photo) throw new Error('This favorite is no longer available on disk');
      // Pinned-target check (backend `photo_apply_favorite`): a target showing
      // its own Web/Video/Application runtime draws that per-display runtime
      // whatever the routed source would show, so the favorite must be refused
      // instead of clobbering the pinned wallpaper. Checked after the favorite
      // lookup, before any source commit/mutation.
      const targetMonitor = monitors.find((m) => m.monitorId === monitorId);
      const pinnedWallpaperId = targetMonitor?.activeWallpaperId
        ?? (targetMonitor?.activeSource.kind === 'workshop' ? targetMonitor.activeSource.wallpaperId : null);
      const pinnedType = pinnedWallpaperId
        ? wallpapers.find((w) => w.wallpaperId === pinnedWallpaperId)?.type
        : undefined;
      if (pinnedType === 'web' || pinnedType === 'video' || pinnedType === 'application') {
        throw new Error(`Display ${monitorId} is showing a Web, video or application wallpaper; switch it to Photos before applying a favorite`);
      }
      // Span routing (`route_apply(target, true)`): the favorite INSTALLS
      // on the routed span-source entry (Rust locks and draws there), not
      // the requested monitor's shadow entry. The persisted PhotoApi
      // source is recorded on the requested entry too (Rust
      // `set_monitor_source(requested)`), so both entries carry it; the
      // changed payload below emits the requested id, like Rust.
      const effectiveMonitorId = routedApplyId(monitorId, true);
      // A photo another display is already showing must not be silently stolen by
      // this apply (backend re-checks the assignment inside its transaction).
      // Rust checks the REQUESTED monitor only (`monitor_id != ?2` with the
      // requested id): a favorite assigned to the routed span SOURCE is
      // "elsewhere" for a secondary's apply and rejects — exempting the
      // routed entry too would let the secondary steal the source's photo.
      const showingElsewhere = Object.entries(currentByMonitor)
        .find(([otherId, p]) => otherId !== monitorId && p?.id === photo.id);
      if (showingElsewhere) {
        throw new Error(`This favorite is already showing on another display (${showingElsewhere[0]})`);
      }
      const shown = { ...photo, lastShownAt: Date.now() };
      const source: WallpaperSource = { kind: 'photo_api' };
      // Retire the REQUESTED carrier's photo — the assignment this apply
      // overwrites (`currentByMonitor[monitorId]` below, like rotation's
      // carrier at `rotate`), never the routed span source's own assignment:
      // span routing moves the install, not the carrier row, so retiring the
      // routed entry would pool the source's photo while leaving the
      // requested monitor's overwritten photo leaked out of every pool.
      retireDisplayPhoto(monitorId);
      shownPool.delete(photo.id);
      // Assignment records under the REQUESTED monitor (Rust
      // `assign_photo_to_monitor(&monitor_id, …)`), like rotation's carrier.
      currentByMonitor = { ...currentByMonitor, [monitorId]: shown };
      stashClobberedSpanSource(effectiveMonitorId, monitorId, { activeSource: source, activeWallpaperId: null });
      monitors = monitors.map((m) => m.monitorId === monitorId || m.monitorId === effectiveMonitorId
        ? { ...m, activeSource: source, activeWallpaperId: null }
        : m);
      clearEmptyPhotoRuntime(effectiveMonitorId);
      queue = queue.filter((p) => p.id !== photo.id);
      favorites.set(photo.id, shown);
      // Shown first, recorded second (history rule): a successful apply enters history.
      recordShownInHistory(shown);
      emitEvent('wallpaper://changed', { monitorId, source: safeClone(source), currentItem: safeClone(shown), transitionUsed: settings.transitionType });
      emitLoadedForPresenting(effectiveMonitorId, null);
      emitEvent('photo-queue://updated', photoStatus());
      return null;
    },
    photo_blacklist_and_skip: (args) => {
      // Serde type check before the updater gate (Rust deserializes the
      // typed argument before the command body, gate included, runs).
      if (typeof args.photoId !== 'string') throw new Error('photo_blacklist_and_skip: photoId must be a string');
      ensureNotUpdaterShutdown();
      // Trimmed once, canonical everywhere below (Rust `blacklist_photo`):
      // the blacklist set, pool lookups/removals and holder matching must
      // all name the same trimmed id.
      const id = rustTrim(args.photoId);
      // The backend deletes the cached file (`file_present = 0`), so its bytes leave
      // `cached_bytes` (SUM over present rows, distinct photos). Capture the photo
      // from whichever pool holds it BEFORE removal so a repeat blacklist — after
      // which it is in no pool — cannot decrement twice.
      const wasBlacklisted = blacklistedIds.has(id);
      const cachedPhoto = queue.find((p) => p.id === id) ?? favorites.get(id) ?? shownPool.get(id)
        ?? Object.values(currentByMonitor).find((p) => p?.id === id);
      // Distinct ids only: the backend insert is ON CONFLICT DO NOTHING, so a repeat
      // blacklist of the same photo must not inflate the count.
      blacklistedIds.add(id);
      favorites.delete(id);
      shownPool.delete(id);
      queue = queue.filter((p) => p.id !== id);
      if (cachedPhoto && !wasBlacklisted) cachedBytes = Math.max(0, cachedBytes - cachedPhoto.bytes);
      // Group holders by routed entry, ONE draw per entry (Rust
      // `photo_blacklist_and_skip` grouping, mirroring `playlist_delete`'s
      // span-shadow handling): span siblings share one drawn runtime on the
      // routed source, so rotating each holder would draw repeatedly onto
      // that entry. The carrier is the routed entry's own monitor when it
      // is among the holders, else the first holder; every other holder's
      // assignment is cleared (the carrier's single replacement draw is
      // what the shared runtime shows).
      //
      // Holders are the UNION Rust derives (`monitors_showing_photo` DB
      // assignments + host entries showing the photo at entry): a span draw
      // assigns under the REQUESTED secondary while its runtime installs on
      // the span SOURCE, so the source's own assignment can be null/stale
      // while the source host entry shows the blacklisted photo. Deriving
      // holders from assignments alone missed the source, making the
      // secondary the carrier — the replacement then assigned to the
      // secondary instead of the span source that draws it. A host entry
      // shows the photo here when its own assignment carries it or a
      // spanned carrier drawing that entry carries it; every presenting
      // monitor of such an entry (source + spanned secondaries) is a holder.
      const assignmentAtBlacklistEntry = { ...currentByMonitor };
      // Own-property read of the snapshot: absent ids read null, never an
      // inherited member (`__proto__`/`constructor`/`toString`).
      const assignmentAtBlacklist = (mid: string): PhotoItem | null =>
        (Object.hasOwn(assignmentAtBlacklistEntry, mid) ? assignmentAtBlacklistEntry[mid] : null) ?? null;
      const holderMonitorIds = Object.entries(assignmentAtBlacklistEntry)
        .filter(([, p]) => p?.id === id)
        .map(([mid]) => mid);
      const addHolderMonitorId = (mid: string): void => {
        if (!holderMonitorIds.includes(mid)) holderMonitorIds.push(mid);
      };
      for (const entry of monitors) {
        const entryShowsBlacklisted = assignmentAtBlacklist(entry.monitorId)?.id === id
          || monitors.some((m) => routedDrawId(m.monitorId) === entry.monitorId
            && assignmentAtBlacklist(m.monitorId)?.id === id);
        if (!entryShowsBlacklisted) continue;
        addHolderMonitorId(entry.monitorId);
        for (const m of monitors) {
          if (routedDrawId(m.monitorId) === entry.monitorId) addHolderMonitorId(m.monitorId);
        }
      }
      const routedGroups: Array<{ routedId: string; members: string[] }> = [];
      for (const mid of holderMonitorIds) {
        const routedId = routedApplyId(mid, true);
        const group = routedGroups.find((g) => g.routedId === routedId);
        if (group) group.members.push(mid);
        else routedGroups.push({ routedId, members: [mid] });
      }
      const carriers = routedGroups.map((g) => g.members.find((m) => m === g.routedId) ?? g.members[0]);
      for (const mid of holderMonitorIds) {
        if (!carriers.includes(mid) && currentPhotoForMonitor(mid)?.id === id) {
          currentByMonitor = { ...currentByMonitor, [mid]: null };
        }
      }
      for (const group of routedGroups) {
        const monitorId = group.members.find((m) => m === group.routedId) ?? group.members[0];
        // The drawn (routed) entry was showing the blacklisted photo when
        // any holder's entry-time assignment carried it, or a carrier
        // drawing the routed entry carried it (the source host entry can
        // show it under a secondary's assignment while the source carrier's
        // own assignment is stale/different). The carrier's CURRENT
        // assignment need not be the blacklisted photo — gating the draw on
        // it would skip the span source entirely (leaving the replacement
        // on the secondary / the blacklisted runtime drawn).
        const groupShowedBlacklisted = group.members.some((m) => assignmentAtBlacklist(m)?.id === id)
          || assignmentAtBlacklist(group.routedId)?.id === id
          || monitors.some((m) => routedDrawId(m.monitorId) === group.routedId
            && assignmentAtBlacklist(m.monitorId)?.id === id);
        if (!groupShowedBlacklisted) continue;
        const p = currentPhotoForMonitor(monitorId);
        const showing = monitors.find((m) => m.monitorId === monitorId);
        if (showing && showing.activeSource.kind !== 'workshop' && showing.activeSource.kind !== 'none') {
          // A replacement may be impossible (e.g. a playlist now showing a Workshop
          // item); the blacklist itself already landed, so a failed skip is not an error.
          try {
            rotate(monitorId);
          } catch {
            // No replacement arrived: clear the on-screen photo (backend Photo{path:None})
            // so the blacklisted photo is not left showing, and report the new status.
            // Only the carrier assignment is nulled when it IS the blacklisted
            // photo (a stale different assignment on the span source stays,
            // like Rust's DB assignment row); the empty host runtime is
            // installed on the DRAWN entry either way.
            if (currentPhotoForMonitor(monitorId)?.id === id) {
              currentByMonitor = { ...currentByMonitor, [monitorId]: null };
            }
            markEmptyPhotoRuntime(routedDrawId(monitorId));
            // The source reported is the DRAWN (routed) entry's, with its
            // transition (`transition_for`): the clear installed on the
            // routed entry, so a span-shadowed secondary's own stale source
            // is not what changed on screen (Rust blacklist clear path).
            const drawnSource = monitors.find((m) => m.monitorId === routedDrawId(monitorId))?.activeSource
              ?? ({ kind: 'photo_api' } as WallpaperSource);
            emitEvent('wallpaper://changed', {
              monitorId,
              source: safeClone(drawnSource),
              currentItem: null,
              transitionUsed: transitionForSource(drawnSource),
            });
            emitEvent('photo-queue://updated', photoStatus());
          }
        } else if (p?.id === id) {
          // Showing on a Workshop/none display cannot rotate; still drop the stale
          // on-screen reference so status never reports the blacklisted photo.
          currentByMonitor = { ...currentByMonitor, [monitorId]: null };
        }
      }
      // Backend ends `photo_blacklist_and_skip` with `emit_status` unconditionally.
      emitEvent('photo-queue://updated', photoStatus());
      return null;
    },
    photo_set_cache_limit: (args) => {
      // Rust takes `max_bytes: u64`: a missing/non-finite/fractional/negative argument
      // fails deserialization BEFORE any clamping (NaN/Infinity serialize to null), so
      // reject it instead of silently mapping it to the 100 MB floor. Valid values
      // clamp to the 100 MB–10 GB contract range (`clamp_max_cache_bytes`).
      const bytes = args.maxBytes;
      // `>= 2^64` is unrepresentable as a Rust u64 (the largest double below it is
      // at most u64::MAX), so serde rejects it before clamping ever applies.
      if (typeof bytes !== 'number' || !Number.isFinite(bytes) || !Number.isInteger(bytes) || bytes < 0 || bytes >= 2 ** 64) {
        throw new Error('photo_set_cache_limit: maxBytes must be a non-negative integer');
      }
      const clamped = Math.min(10 * 1024 * MB, Math.max(100 * MB, bytes));
      settings = { ...settings, maxPhotoCacheBytes: clamped };
      // Backend `plan_cache_eviction` (incoming = 0 for a limit change) —
      // the same post-commit eviction `refillQueue` runs after each
      // download (see `evictOverCacheLimit`).
      evictOverCacheLimit();
      emitEvent('photo-queue://updated', photoStatus());
      return null;
    },
    photo_clear_cache: () => {
      queue = queue.filter((p) => p.isFavorite);
      // Non-favorite previously-shown files are cleared too (favorites stay cached).
      for (const id of [...shownPool.keys()]) {
        if (!favorites.has(id)) shownPool.delete(id);
      }
      const kept = [...favorites.values(), ...Object.values(currentByMonitor)].filter((p): p is PhotoItem => !!p);
      cachedBytes = [...new Map(kept.map((p) => [p.id, p])).values()].reduce((sum, p) => sum + p.bytes, 0);
      // Backend `photo_clear_cache` ends with `emit_status`.
      emitEvent('photo-queue://updated', photoStatus());
      return null;
    },
    photo_reset_history: (args) => {
      // Absent slug (None) resets every album; a present slug is normalized with
      // `parse_album_slug` semantics and a malformed one (incl. empty/whitespace)
      // matches nothing — it must never widen to a reset-all. On-screen photos keep
      // their history either way (backend `reset_exhausted_filter_history`).
      const onScreen = onScreenCountByAlbum();
      // `album_slug: Option<String>`: a function/symbol value JSON-drops to
      // absent (None = reset every album), never a wrong-typed rejection.
      const albumSlugOpt = optionArgValue(args.albumSlug);
      if (albumSlugOpt === undefined || albumSlugOpt === null) {
        historyByAlbum.clear();
        for (const [slug, count] of onScreen) historyByAlbum.set(slug, count);
        // Only the distinct on-screen photos keep a history row (per-photo_id).
        historyPhotoIds.clear();
        for (const p of Object.values(currentByMonitor)) {
          if (p) historyPhotoIds.set(p.id, p.albumSlug);
        }
        // History rows are gone except on-screen ids: previously-shown cached
        // photos are unused again and return to the queue (all albums).
        returnShownPoolToQueue(null);
      } else {
        if (typeof albumSlugOpt !== 'string') throw new Error('photo_reset_history: albumSlug must be a string');
        const slug = parseAlbumSlug(albumSlugOpt);
        if (!slug) {
          runAwaitedActiveFilterRefill();
          return null;
        }
        const keep = onScreen.get(slug) ?? 0;
        if (keep > 0) historyByAlbum.set(slug, keep);
        else historyByAlbum.delete(slug);
        // Prune this album's history ids except the on-screen ones, which keep
        // their row (and stay counted in `keep` above).
        const onScreenIds = new Set(
          Object.values(currentByMonitor).filter((p) => p?.albumSlug === slug).map((p) => p!.id),
        );
        for (const [id, album] of [...historyPhotoIds]) {
          if (album === slug && !onScreenIds.has(id)) historyPhotoIds.delete(id);
        }
        for (const id of onScreenIds) historyPhotoIds.set(id, slug);
        returnShownPoolToQueue(slug);
      }
      runAwaitedActiveFilterRefill();
      return null;
    },

    // --- Steam Workshop & Wallpaper Engine ---
    steam_browse_workshop: (args) => {
      // Mirror the backend `browse_url` validation (and the serde defaults for
      // missing fields): bogus page/sort/days or overlong/control search/tags
      // reject instead of returning a page.
      if (!args.query || typeof args.query !== 'object') {
        throw new Error('Workshop browse query must be an object');
      }
      // Serde seq form is ACCEPTED: an array maps fields in struct order (search,
      // sort, page, days, tags) with missing trailing fields taking the struct
      // defaults — so `[]` is all-defaults. Explicit undefined/holes inside the
      // array length serialize as null and reject below like wrong-typed fields.
      const queryArray = Array.isArray(args.query) ? args.query : null;
      // Serde seq arity: extra elements beyond the 5 struct fields reject.
      // The seq length is captured ONCE so a per-read-varying length getter
      // cannot pair the arity verdict with a different bound in the map.
      const querySeqLength = queryArray ? queryArray.length : 0;
      if (queryArray && querySeqLength > 5) {
        throw new Error('Workshop browse query must have at most 5 fields');
      }
      const query = (queryArray
        ? Object.fromEntries(
          (['search', 'sort', 'page', 'days', 'tags'] as const)
            .map((key, index) => [key, index < querySeqLength ? (queryArray[index] ?? null) : undefined] as const)
            .filter(([, value]) => value !== undefined),
        )
        // Map form: JSON-drop snapshot (own keys only; function/symbol
        // fields drop like missing ones instead of rejecting).
        : jsonObjectSnapshot(args.query as Record<string, unknown>)) as Partial<WorkshopBrowseQuery>;
      const hasControl = (value: string) => /[\u0000-\u001f\u007f-\u009f]/.test(value);
      // `sort: WorkshopSort` is an externally-tagged unit enum: the bare
      // string and the single-key map form `{"trending": null}` both
      // deserialize; anything else (incl. a seq-form element, which
      // serializes as null) rejects. The sort enum validates BEFORE the
      // page body check (serde enum deserialization precedes the body).
      const sort = unitEnumVariant(query.sort === undefined ? 'trending' : query.sort,
        ['trending', 'most_subscribed', 'newest', 'top_rated']);
      if (!sort) {
        throw new Error(`Unknown Workshop sort: ${String(query.sort)}`);
      }
      const page = query.page === undefined ? 1 : query.page;
      if (typeof page !== 'number' || !Number.isInteger(page) || page < 1 || page > 1000) {
        throw new Error('Workshop page must be between 1 and 1000');
      }
      const days = query.days === undefined ? 7 : query.days;
      if (![7, 30, 90, 365, -1].includes(days as number)) {
        throw new Error('Invalid trending period');
      }
      const search = query.search === undefined ? '' : query.search;
      if (typeof search !== 'string' || [...search].length > 200 || hasControl(search)) {
        throw new Error('Search is too long or contains control characters');
      }
      const tags = query.tags === undefined ? [] : query.tags;
      // Checked BY INDEX, not `.some`: a sparse hole serializes as null on the
      // wire and must reject — `.some` would skip the hole entirely. Each
      // entry is read ONCE into the validated snapshot (with the length
      // captured once) and the filter below matches against THAT snapshot:
      // re-reading the live array would pair the verdict with a second,
      // possibly different per-read value.
      const tagsLength = Array.isArray(tags) ? tags.length : 0;
      let tagsInvalid = !Array.isArray(tags) || tagsLength > 16;
      const validatedTags: string[] = [];
      if (Array.isArray(tags) && !tagsInvalid) {
        for (let i = 0; i < tagsLength; i += 1) {
          const tag: unknown = tags[i] ?? null;
          if (typeof tag !== 'string' || !tag || [...tag].length > 80 || hasControl(tag)) {
            tagsInvalid = true;
            break;
          }
          validatedTags.push(tag);
        }
      }
      if (tagsInvalid) {
        throw new Error('Invalid Workshop filters');
      }
      const samples = [
        { ...previewFor('3800000001'), title: 'Quiet mountain lake', tags: ['Scene', 'Nature', 'Wallpaper'], author: 'Landscape Studio', subscribers: 14250, rating: 5 },
        { ...previewFor('3800000002'), title: 'City after dark', tags: ['Video', 'City', 'Wallpaper'], author: 'Nightfall', subscribers: 9600, rating: 4 },
        { ...previewFor('3800000003'), title: 'Minimal orbit', tags: ['Web', 'Abstract', 'Wallpaper'], author: 'Orbit', subscribers: 4100, rating: 4 },
      ];
      // Rust sends `search.trim()` to Workshop (`searchtext`), so the
      // mock filter trims (Rust trim) before matching: a padded search
      // matches the unpadded title text, and a whitespace-only search
      // filters nothing.
      const trimmedSearch = rustTrim(search);
      const items = samples.filter((item) => (!trimmedSearch || item.title.toLowerCase().includes(trimmedSearch.toLowerCase())) && validatedTags.every((t) => item.tags.includes(t)));
      return { items: page === 1 ? items : [...items].reverse(), page, totalPages: items.length ? 3 : 1, totalItems: items.length * 3,
        tagGroups: [{name: 'Type', tags: ['Scene','Video','Web','Application'].map((tag) => ({tag, label: tag}))}, {name:'Genre', tags:['Nature','City','Abstract'].map((tag) => ({tag,label:tag}))}, {name:'Resolution', tags:[{tag:'1920 x 1080',label:'1920 x 1080'}]}, {name:'Miscellaneous', tags:[{tag:'Audio responsive',label:'Audio responsive'}]}, {name:'Age Rating', tags:[{tag:'Everyone',label:'Everyone'}]}] };
    },
    steam_guest_availability: (args) => {
      // Serde parity: `workshop_ids: Vec<String>` — a missing/null/non-array value
      // or any non-string entry fails deserialization instead of defaulting/coercing.
      // Checked BY INDEX: a sparse hole serializes as null and must reject —
      // `.some` would skip it.
      // The ids are read ONCE into a validated snapshot (length captured
      // once, each entry read once): the length cap and the result map
      // below consume that snapshot, never the live array — a
      // per-read-varying entry/length getter must not pair the validation
      // verdict with a second read's values.
      const rawWorkshopIds: unknown = args.workshopIds;
      const workshopIdsLength = Array.isArray(rawWorkshopIds) ? rawWorkshopIds.length : 0;
      let workshopIdsInvalid = !Array.isArray(rawWorkshopIds);
      const validatedWorkshopIds: string[] = [];
      if (Array.isArray(rawWorkshopIds) && !workshopIdsInvalid) {
        for (let i = 0; i < workshopIdsLength; i += 1) {
          const workshopId: unknown = rawWorkshopIds[i] ?? null;
          if (typeof workshopId !== 'string') { workshopIdsInvalid = true; break; }
          validatedWorkshopIds.push(workshopId);
        }
      }
      if (workshopIdsInvalid) {
        throw new Error('steam_guest_availability: workshopIds must be an array of strings');
      }
      const ids = validatedWorkshopIds;
      if (ids.length > 30) throw new Error('Check at most 30 wallpapers at a time.');
      // Backend (`guest_download::valid_guest_id`): only a canonical Workshop id
      // (ASCII digits, leading zeros stripped, 6–12 significant digits, non-zero)
      // is probed; anything else is reported 'unknown' under the caller's own
      // spelling, never a definitive available/unavailable.
      const isValidGuestId = (id: string): boolean => {
        if (!/^\d+$/.test(id)) return false;
        const stripped = id.replace(/^0+/, '');
        return stripped.length >= 6 && stripped.length <= 12;
      };
      // Browser preview heuristic for valid ids: odd last digit is on GGNetwork,
      // 8 is unreachable, the rest are not.
      return Object.fromEntries(ids.map((id) => [id, !isValidGuestId(id) || id.endsWith('8') ? 'unknown' : Number(id.slice(-1)) % 2 === 1 ? 'available' : 'unavailable']));
    },
    steam_inspect_url: (args) => previewFor(parseWorkshopId(args.urlOrId)),
    steam_download_workshop_item: (args) => {
      // Rust order: serde deserializes BOTH typed arguments (`url_or_id:
      // String`, then `source: Option<WorkshopDownloadSource>`) before the
      // body runs `parse_workshop_url_or_id` — so the url TYPE check and the
      // source-enum check precede the semantic id parse (an invalid source
      // beats an unparseable id string, never the other way round).
      if (typeof args.urlOrId !== 'string') {
        throw new Error(`Invalid Steam Workshop URL or ID: ${String(args.urlOrId ?? '')}`);
      }
      // Serde parity: `source: Option<WorkshopDownloadSource>` — a present value
      // must be the unit enum in string form ('steam'/'ggnetwork') or the
      // externally-tagged map form (`{"steam": null}`); anything else (incl.
      // non-strings, seq forms and non-null map contents) fails
      // deserialization before the download tracks. A function/symbol value
      // JSON-drops to absent (None), like a missing field.
      const downloadSource = optionArgValue(args.source);
      if (downloadSource !== undefined && downloadSource !== null
        && !unitEnumVariant(downloadSource, ['steam', 'ggnetwork'])) {
        throw new Error(`Unknown download source: expected 'steam' or 'ggnetwork'`);
      }
      const workshopId = parseWorkshopId(args.urlOrId);
      // Steam admission gate: no new download may register once the session
      // is shutting down. This refusal is PRE-track (`track_download` in
      // Rust refuses before any registration and before any progress emit),
      // so it is deterministic: the exact Rust track refusal text and NO
      // progress events at all.
      if (updaterShutdownRequested) {
        throw new Error('Downloads are unavailable while TruongPaper is shutting down');
      }
      // Backend `track_download`: a second download of the same id is rejected and the
      // first download's record/steps stay exactly as they were.
      if (activeDownloads.has(workshopId)) throw new Error('This wallpaper is already downloading.');
      // Backend sign-in gate (`saved_username` for the Steam source, after
      // `track_download`): the default/steam source with nobody signed in
      // rejects BEFORE anything registers (the Rust guard drops, so no
      // download record survives). The guest/GGNetwork source is exempt.
      const resolvedSource = downloadSource === undefined || downloadSource === null
        ? 'steam' : unitEnumVariant(downloadSource, ['steam', 'ggnetwork']);
      if (resolvedSource === 'steam' && !steamAccount) {
        throw new Error('Sign in to Steam first (QR code or username/password)');
      }
      const preview = previewFor(workshopId);
      const wallpaperId = `workshop:${workshopId}`;
      // A download started AFTER a delete is a fresh re-download: spend the
      // deleting tombstone so its completion may re-add the row. (A download
      // started BEFORE the delete keeps the tombstone its completion checks.)
      deletingWallpaperIds.delete(wallpaperId);
      const record = { cancelled: false, steamSource: resolvedSource === 'steam' };
      activeDownloads.set(workshopId, record);
      const steps = [0, 12, 27, 42, 58, 73, 88, 100];
      steps.forEach((pct, i) => {
        schedule(() => {
          if (updaterShutdownRequested || record.cancelled || activeDownloads.get(workshopId) !== record) return;
          // Tombstoned mid-flight (a delete of this id landed after the
          // download started): Rust refuses the commit — the command
          // rejects with "being deleted" and the outer handler emits an
          // ERROR-state progress (0%, error detail), never a 100%
          // completed. Mirror the observable progress here: no library
          // row, no completed emit.
          const tombstonedAtCommit = pct === 100 && deletingWallpaperIds.has(wallpaperId);
          if (pct === 100 && !tombstonedAtCommit && !wallpapers.some((w) => w.workshopId === workshopId)) {
            wallpapers = [
              ...wallpapers,
              {
                wallpaperId,
                workshopId,
                title: preview.title,
                type: 'scene',
                previewPath: preview.previewUrl,
                installDir: `/mock/TruongPaper/workshop/${workshopId}`,
                bytes: preview.fileSizeBytes,
                audioReactive: false,
                windowsOnly: false,
                projectJson: { title: preview.title, type: 'scene', file: 'scene.json', tags: preview.tags, general: { properties: {} } },
                userProperties: {},
                adjustments: { ...DEFAULT_ADJUSTMENTS },
                isFavorite: false,
              },
            ];
            // Stored as '{}' adjustments backend-side: fitMode resolves at read.
            fitModeUnsetWallpaperIds.add(wallpaperId);
          }
          if (tombstonedAtCommit) {
            emitEvent('steam-download://progress', {
              workshopId,
              title: preview.title,
              progressPercent: 0,
              state: 'error',
              error: 'This wallpaper is being deleted; please try downloading it again in a moment',
            });
          } else {
            emitEvent('steam-download://progress', {
              workshopId,
              title: preview.title,
              progressPercent: pct,
              state: pct === 100 ? 'completed' : 'downloading',
            });
          }
          if (pct === 100) activeDownloads.delete(workshopId);
        }, 350 * (i + 1));
      });
      return wallpaperId;
    },
    steam_login_qr: () => {
      ensureSteamSessionNotShuttingDown();
      // A newer sign-in supersedes any pending attempt (backend generation bump):
      // reject the prior QR/credentials promise instead of orphaning it.
      supersedePendingSteamLogins();
      const generation = ++steamLoginGeneration;
      // Promise first (its executor runs synchronously and registers the rejecter), so
      // an immediate scheduler still sees the pending sign-in when the QR step fires.
      // Like DepotDownloader, wait until the phone approves (never in the preview) or a
      // cancel/logout rejects the sign-in as cancelled.
      const promise = new Promise<string>((_resolve, reject) => { rejectQrLogin = reject; });
      promise.catch(() => {}); // callers that discard the promise must not leak an unhandled rejection
      schedule(() => {
        if (!updaterShutdownRequested && generation === steamLoginGeneration && rejectQrLogin) {
          emitEvent('steam-auth://qr-matrix', { matrix: buildDemoQrMatrix() });
        }
      }, 400);
      return promise;
    },
    steam_login_credentials: (args) => {
      // Backend order (`steam.rs`): `validate_password` first, then
      // `validate_username` — an invalid attempt never supersedes a pending one.
      const password = typeof args.password === 'string' ? args.password : '';
      if (!password) throw new Error('Steam password must not be empty');
      if (/[\r\n]/.test(password)) throw new Error('Steam password must not contain line breaks');
      const username = rustTrim(typeof args.username === 'string' ? args.username : '');
      const badUsernameChar = (char: string): boolean => {
        const cp = char.codePointAt(0) ?? 0;
        return cp <= 0x1f || (cp >= 0x7f && cp <= 0x9f) || cp === 0x061c || cp === 0x180e
          || (cp >= 0x200b && cp <= 0x200f) || (cp >= 0x202a && cp <= 0x202e)
          || (cp >= 0x2060 && cp <= 0x2064) || (cp >= 0x2066 && cp <= 0x206f) || cp === 0xfeff;
      };
      if (!username || username.startsWith('-')
        || [...username].some((char) => isRustWhitespace(char) || badUsernameChar(char))) {
        throw new Error('Invalid Steam account name');
      }
      // Steam admission gate after validation (backend order): a shut-down
      // sign-in refuses with the Rust admission text without superseding
      // any pending attempt.
      ensureSteamSessionNotShuttingDown();
      supersedePendingSteamLogins();
      // Quiesce in-flight downloads BEFORE the token wipe/account switch
      // (backend `quiesce_downloads` at credentials login, after cancelling
      // pending logins): cancel every in-flight download — Steam-source and
      // GGNetwork guest alike — emitting each one's terminal 0% `cancelled`
      // progress and clearing the registry, so no scheduled step can
      // complete or add its wallpaper under the account being replaced.
      // SAME-ACCOUNT SKIP (Rust `signed_in`): re-logging in as the account
      // already signed in (ASCII-case-insensitive) is not a switch — the
      // in-flight downloads are authenticated as that very account, so
      // they keep running instead of being quiesced.
      const signedInSameAccount = steamAccount !== null && eqIgnoreAsciiCase(steamAccount, username);
      if (!signedInSameAccount) cancelActiveDownloads(false);
      const generation = ++steamLoginGeneration;
      let loginFinished = false;
      const promise = new Promise<string>((resolve, reject) => {
        const finishLogin = (): void => {
          if (loginFinished) return;
          loginFinished = true;
          // Unregister the 2FA sender at FINISH (not at the first submit):
          // a second valid submit inside the scheduled window is accepted
          // (buffered) like the Rust channel sender, and this idempotent
          // finish makes its scheduled callback a no-op.
          if (finishSteamLogin === finishLogin) finishSteamLogin = null;
          // Quiesce at FINISH when switching accounts (backend
          // `save_signed_in_account` parity): downloads STARTED during
          // this pending attempt were authenticated as the PREVIOUS
          // account, so switching to a different one quiesces them now,
          // before the account assignment below. Re-logging in as the
          // same account (or a first sign-in with no previous account)
          // is not a switch and does not quiesce.
          const previousAccount = steamAccount;
          if (previousAccount !== null && !eqIgnoreAsciiCase(previousAccount, username)) {
            cancelActiveDownloads(false);
          }
          // Superseded/cancelled by a reentrant call during the quiesce
          // emits above: the pending promise was already rejected through
          // `cancelCredentialsLogin`, so never resurrect the account.
          if (generation !== steamLoginGeneration) return;
          cancelCredentialsLogin = null;
          steamAccount = username;
          resolve(steamAccount);
        };
        finishSteamLogin = finishLogin;
        cancelCredentialsLogin = reject;
      });
      promise.catch(() => {}); // callers that discard the promise must not leak an unhandled rejection
      schedule(
        () => {
          if (!updaterShutdownRequested && generation === steamLoginGeneration && cancelCredentialsLogin) {
            emitEvent('steam-auth://need-2fa', { kind: 'totp', prompt: 'Enter the code from your Steam Mobile Authenticator' });
          }
        },
        300
      );
      return promise;
    },
    steam_submit_2fa_code: (args) => {
      if (typeof args.code !== 'string' || !/^[A-Za-z0-9]{4,10}$/.test(rustTrim(args.code))) throw new Error('Invalid Steam Guard code');
      // Format first, then the waiting sign-in (backend order): a valid code with no
      // credentials sign-in in flight is an error, not a silent success.
      if (!finishSteamLogin) throw new Error('No Steam sign-in is waiting for a code');
      const finish = finishSteamLogin;
      // The sender STAYS registered until `finish` actually runs (which
      // unregisters it) or a supersede/cancel unregisters it: a second
      // valid submit inside the scheduled window is accepted (its code is
      // buffered, like the Rust `two_fa_sender` channel) instead of
      // throwing "no sign-in waiting" after the first submit cleared it.
      // The finish closure is idempotent, so the second submit's scheduled
      // callback cannot double-finish the login.
      // `cancelCredentialsLogin` likewise stays set until `finish` runs: a
      // cancel/logout landing in the scheduled window must still reject the promise
      // (the generation guard below then stops the account being resurrected).
      const generation = steamLoginGeneration;
      schedule(() => { if (!updaterShutdownRequested && generation === steamLoginGeneration) finish(); }, 200);
      return null;
    },
    steam_logout: () => {
      // Quiesce downloads BEFORE the wipe (backend `quiesce_downloads` under the
      // login gate): cancel every in-flight download so no scheduled step can
      // emit a completed progress or add its wallpaper after sign-out. Each
      // cancelled download first emits its terminal 0% cancelled progress
      // (the Rust outer handler's cancelled report for the
      // "Download cancelled." failure), before the registry clears.
      cancelActiveDownloads(false);
      steamAccount = null;
      // Sign-out aborts in-flight sign-ins too (backend `cancel_logins_inner` under the
      // login gate): pending QR and credentials logins both reject as cancelled.
      settlePendingSteamLogins();
      return null;
    },
    steam_cancel_download: (args) => {
      const workshopId = parseWorkshopId(args.urlOrId);
      const record = activeDownloads.get(workshopId);
      if (!record) return false;
      record.cancelled = true;
      activeDownloads.delete(workshopId);
      // Rust cancelled progress carries NO error detail (`detail` is only
      // `Some` for the `error` state; the field is skip-serialized when
      // absent) — omit the key entirely, don't mirror the rejection text.
      emitEvent('steam-download://progress', {
        workshopId,
        title: previewFor(workshopId).title,
        progressPercent: 0,
        state: 'cancelled',
      });
      return true;
    },
    gpu_list_adapters: () => {
      // Mirror backend `rank_adapters` over the two mock adapters (the mock's
      // displays hang off the NVIDIA card, as `recommended` has always said):
      // a named adapter matches case-insensitively (trimmed); an unmatched
      // name falls back to integrated-first, so the AMD card is in use — never
      // the dedicated one just because the name failed to match.
      const candidates = [
        { name: 'AMD Radeon(TM) Graphics', kind: 'integrated' as const },
        { name: 'NVIDIA GeForce RTX 4080', kind: 'dedicated' as const },
      ];
      const prefRaw = rustTrim(settings.renderGpu);
      const named = prefRaw.startsWith('adapter:') ? rustTrim(prefRaw.slice('adapter:'.length)) : null;
      const namedIndex = named
        ? candidates.findIndex((c) => c.name.trim().toLowerCase() === named.toLowerCase())
        : -1;
      let inUseIndex: number;
      if (prefRaw === 'dedicated') inUseIndex = candidates.findIndex((c) => c.kind === 'dedicated');
      else if (prefRaw === 'integrated') inUseIndex = candidates.findIndex((c) => c.kind === 'integrated');
      else if (named) inUseIndex = namedIndex >= 0 ? namedIndex : candidates.findIndex((c) => c.kind === 'integrated');
      else inUseIndex = candidates.findIndex((c) => c.name === 'NVIDIA GeForce RTX 4080'); // auto: display GPU
      return candidates.map((c, i) => ({
        ...c,
        recommended: c.name === 'NVIDIA GeForce RTX 4080',
        inUse: i === inUseIndex,
      }));
    },
    playlist_export: (args) => {
      if (typeof args.path !== 'string') throw new Error('playlist_export: path must be a string');
      if (typeof args.contents !== 'string') throw new Error('playlist_export: contents must be a string');
      // Mirror check_playlist_export: a chosen file and our export format are required.
      const path = args.path;
      const contents = args.contents;
      if (!rustTrim(path)) throw new Error('Choose a file for the playlists');
      // Rust `check_playlist_export` caps at `MAX_PLAYLIST_EXPORT_BYTES`
      // (5 MiB) and reports the byte count — the importer accepts at most
      // that, so a larger export would be unwritable elsewhere.
      const exportBytes = new TextEncoder().encode(contents).length;
      if (exportBytes > 5 * 1024 * 1024) {
        throw new Error(`Playlist export is larger than 5 MB (${exportBytes} bytes); the playlist importer accepts at most 5 MB, so it was not written`);
      }
      let parsed: unknown;
      try {
        parsed = JSON.parse(contents);
      } catch {
        throw new Error('Not a playlist export');
      }
      if (!parsed || typeof parsed !== 'object' || (parsed as { format?: unknown }).format !== 'truongpaper-playlists') {
        throw new Error('Not a playlist export');
      }
      return null;
    },
    steam_cancel_login: () => {
      // Settle QR and credentials sign-ins alike (the backend rejects both as
      // cancelled), or their promises would pend forever after the window closed.
      settlePendingSteamLogins();
      return null;
    },
    steam_account: () => steamAccount,
    steam_sync_local_folders: () => wallpapersForRead(),
    library_list_wallpapers: () => wallpapersForRead(),
    library_import_local: (args) => {
      if (typeof args.path !== 'string') throw new Error('library_import_local: path must be a string');
      const path = args.path;
      if (!path) throw new Error('Choose a folder or a video file.');
      // Canonicalize lexically first (Rust hashes the canonicalized source
      // path): trailing separators name the last segment, not an empty one
      // (`/a/b/` is `b`), and `.`/`..`/duplicate separators resolve away.
      const canonicalPath = canonicalMockPathForHash(path);
      const name = canonicalPath.split('/').pop() || 'item';
      // Rust `Path::file_stem`: cut at the LAST dot only when it is not
      // the leading dot — a dotfile `.hidden` has stem `.hidden` (its
      // leading dot is not an extension separator), so its slug is
      // `hidden` and its title `.hidden`, never an empty stem.
      const stemDotIndex = name.lastIndexOf('.');
      const stem = stemDotIndex > 0 ? name.slice(0, stemDotIndex) : name;
      // Rust `Path::extension`: a dotfile like `.mp4` (leading dot, no other
      // dot) has NO extension — `is_video` is false there, and importing it
      // as a file rejects. Reject the same shape (a video-looking suffix a
      // Rust extension read cannot see) instead of accepting it as a video
      // with an empty stem.
      const dotIndex = name.lastIndexOf('.');
      const rustExtension = dotIndex > 0 ? name.slice(dotIndex + 1) : null;
      if (rustExtension === null && /\.(mp4|webm|mov|mkv)$/i.test(name)) {
        throw new Error('Choose a folder with project.json or a .mp4, .webm, .mov or .mkv video.');
      }
      // Rust `is_video` folds with `to_ascii_lowercase` (local_import.rs):
      // ASCII-only folding, NEVER JS `toLowerCase()` — the latter folds
      // U+212A KELVIN SIGN to `k`, accepting `clip.m\u212Av` as `mkv`.
      const asciiLowerExtension = (ext: string): string =>
        ext.replace(/[A-Z]/g, (c) => c.toLowerCase());
      const isVideo = rustExtension !== null
        && ['mp4', 'webm', 'mov', 'mkv'].includes(asciiLowerExtension(rustExtension));
      // A name whose extension only folds to a video extension under
      // UNICODE folding (e.g. the Kelvin sign) is a video-looking FILE
      // Rust rejects (`is_video` false on a file): mirror that rejection
      // instead of accepting it as a scene folder.
      if (!isVideo && rustExtension !== null
        && ['mp4', 'webm', 'mov', 'mkv'].includes(rustExtension.toLowerCase())) {
        throw new Error('Choose a folder with project.json or a .mp4, .webm, .mov or .mkv video.');
      }
      // Rust branches on the real filesystem (dir -> folder, file -> video
      // only); the mock has no FS, so known media files outside the video
      // list reject as files while dotted folder names import as scenes.
      if (!isVideo && rustExtension !== null
        && ['avi', 'm4v', 'wmv', 'flv', 'mpg', 'mpeg', '3gp', '3gpp', 'ogv', 'ts', 'm2ts', 'rm', 'rmvb', 'asf', 'divx', 'f4v', 'vob']
          .includes(asciiLowerExtension(rustExtension))) {
        throw new Error('Choose a folder with project.json or a .mp4, .webm, .mov or .mkv video.');
      }
      // Mirror Rust `slugify` (local_import.rs) EXACTLY: map each char
      // (ASCII-alphanumeric → lowercase, anything else → `-`, NO collapsing
      // of dash runs), truncate to 40 chars, THEN trim ALL leading/trailing
      // dashes, falling back to `item` when nothing remains.
      const slug = (() => {
        let mapped = [...stem].map((c) => (/[A-Za-z0-9]/.test(c) ? c.toLowerCase() : '-')).join('');
        mapped = mapped.slice(0, 40).replace(/^-+|-+$/g, '');
        return mapped || 'item';
      })();
      // Backend identity (`folder_name_for`): `<slug>-<hash128 of canonical
      // source path>` — a FIXED suffix would collapse same-stem imports from
      // distinct sources onto one id (presets/monitors cross-attaching).
      const hash = importHash128(canonicalPath);
      const wallpaperId = `local:${slug}-${hash}`;
      // Backend `sanitize_discovered_title` (db.rs): Rust-trim the stem and
      // cap at 128 chars; a whitespace-only stem falls back to the install
      // folder name (`<slug>-<hash>` here), then "Untitled".
      const title = ((): string => {
        const capped = [...rustTrim(stem)].slice(0, 128).join('');
        if (capped) return capped;
        const folder = [...rustTrim(`${slug}-${hash}`)].slice(0, 128).join('');
        return folder || 'Untitled';
      })();
      // Rust `upsert_discovered` ON CONFLICT refreshes metadata only: the
      // stored user properties, adjustments and favorite flag survive a
      // re-import of the same id. A fresh {} / default-adjustments /
      // unfavorited row would silently wipe the user's edits.
      const existing = wallpapers.find((w) => w.wallpaperId === wallpaperId);
      const item: WallpaperItem = {
        wallpaperId,
        title,
        type: isVideo ? 'video' : 'scene',
        // Slice by CODE POINTS, never UTF-16 units: `stem.slice(0, 12)`
        // could split a surrogate pair and poison the SVG label.
        previewPath: svgThumb('#0ea5e9', '#0f172a', [...stem].slice(0, 12).join('')),
        installDir: `/mock/TruongPaper/local/${slug}-${hash}`,
        bytes: 24 * MB,
        audioReactive: false,
        windowsOnly: false,
        // Rust writes the copied video as `<slugify(stem)>.<lowercase ext>`
        // and points `project.json.file` at that name — never the source's
        // original stem/spelling/case.
        projectJson: { title: stem, type: isVideo ? 'video' : 'scene', file: isVideo ? `${slug}.${asciiLowerExtension(rustExtension ?? 'mp4')}` : 'scene.json', general: { properties: {} } },
        userProperties: existing ? { ...existing.userProperties } : {},
        adjustments: existing ? { ...existing.adjustments } : { ...DEFAULT_ADJUSTMENTS },
        isFavorite: existing ? existing.isFavorite : false,
      };
      wallpapers = [...wallpapers.filter((w) => w.wallpaperId !== wallpaperId), item];
      // A brand-new row stores '{}' adjustments backend-side: fitMode
      // resolves at read. A conflict keeps the stored adjustments (and its
      // explicit/unset fitMode state) untouched.
      if (!existing) fitModeUnsetWallpaperIds.add(wallpaperId);
      return resolveWallpaperForRead(item);
    },
    library_delete_wallpaper: (args) => {
      if (typeof args.wallpaperId !== 'string') throw new Error('library_delete_wallpaper: wallpaperId must be a string');
      // Trim-resolve once to the stored row (Rust `delete_wallpaper`):
      // every scrub below (row, presets, playlist items, monitors) names
      // the canonical stored id, so a padded delete id removes the row
      // and everything attached to it instead of stranding them.
      const resolvedDelete = resolveWallpaperByTrimmedId(args.wallpaperId);
      if (!resolvedDelete) {
        throw new Error(`Wallpaper '${args.wallpaperId}' is not in the library`);
      }
      const wallpaperId = resolvedDelete.wallpaperId;
      // Register in the deleting set first: a download of this id completing
      // after this delete must not re-add the row it just removed.
      deletingWallpaperIds.add(wallpaperId);
      // Displays showing it *via a playlist* keep their playlist source and advance
      // to the next remaining playable item (backend `switch_monitors_off`); only
      // direct displays and dropped-playlist displays fall back to Photos.
      const viaPlaylistMonitorIds = monitors
        .filter((m) => m.activeSource.kind === 'playlist' && m.activeWallpaperId === wallpaperId)
        .map((m) => m.monitorId);
      // Pinned-draw refusals captured BEFORE the wallpaper row (and the
      // PhotoApi rewrite below) destroy the pinned evidence: a pinned
      // display's type lookup needs the row, and the rewrite to
      // photo_api/null erases the pin `rotate`'s guard keys on — letting
      // a fallback draw land on (and clobber) the span source. Captured
      // for every monitor now; consulted by the fallback draws below.
      const pinnedDrawRefusalsBeforeDelete = new Map<string, string>();
      // Previous non-Photo runtimes captured at the same pre-rewrite point
      // (Rust `show_photo`'s `previous_before_rotate`): the PhotoApi rewrite
      // below erases the non-Photo evidence, so a fallback draw that fails
      // without this capture wrongly takes the empty-Photo{None} success
      // path (changed emit + photo_api left behind) instead of the silent
      // rollback-and-throw over the runtime still on screen.
      const previousRuntimesBeforeDelete = new Map<string, MonitorInfo | null>();
      for (const m of monitors) {
        const refusal = pinnedDrawRefusal(m.monitorId, routedApplyId(m.monitorId, true));
        if (refusal) pinnedDrawRefusalsBeforeDelete.set(m.monitorId, refusal);
        previousRuntimesBeforeDelete.set(
          m.monitorId,
          previousNonPhotoRuntime(m.monitorId, routedApplyId(m.monitorId, true)),
        );
      }
      wallpapers = wallpapers.filter((w) => w.wallpaperId !== wallpaperId);
      fitModeUnsetWallpaperIds.delete(wallpaperId);
      // Presets cascade-delete with the wallpaper (backend deletes the rows in the
      // same transaction), so no orphaned preset survives the delete.
      for (let i = presets.length - 1; i >= 0; i -= 1) {
        if (presets[i].wallpaperId === wallpaperId) presets.splice(i, 1);
      }
      // Mirror the backend scrub: drop the item from every playlist and delete
      // playlists it empties *or leaves with no item its mode allows* (e.g.
      // workshop_only left with only photo draws).
      const droppedPlaylists = new Set<string>();
      playlists = playlists
        .map((p) => ({ ...p, items: p.items.filter((i) => !(i.kind === 'workshop' && wallpaperIdsEquivalentForMock(i.wallpaperId, wallpaperId))) }))
        .filter((p) => {
          if (!p.items.some((item) => playlistItemAllowed(p, item))) droppedPlaylists.add(p.playlistId);
          return p.items.some((item) => playlistItemAllowed(p, item));
        });
      const photoFallbackMonitorIds = monitors
        .filter((m) => (m.activeWallpaperId === wallpaperId && m.activeSource.kind !== 'playlist')
          || (m.activeSource.kind === 'playlist' && droppedPlaylists.has(m.activeSource.playlistId)))
        .map((m) => m.monitorId);
      monitors = monitors.map((m) => {
        const direct = m.activeWallpaperId === wallpaperId && m.activeSource.kind !== 'playlist';
        const viaDropped = m.activeSource.kind === 'playlist' && droppedPlaylists.has(m.activeSource.playlistId);
        if (direct || viaDropped) playlistIndexByMonitor.delete(m.monitorId);
        return direct || viaDropped ? { ...m, activeSource: { kind: 'photo_api' } as WallpaperSource, activeWallpaperId: null } : m;
      });
      // Backend `switch_monitors_off` applies the Photo API fallback for real
      // (`apply_source` -> `show_photo`): draw + emit, not just a source rewrite.
      // Fallback applies are spawn-point gated like Rust's `switch_monitors_off`
      // applies: after updater shutdown they refuse, and the failure is
      // swallowed — the row deletion itself already succeeded.
      // Group by DRAWN entry: the persisted lists above enumerate both
      // entries a routed span apply recorded the deleted wallpaper on
      // (span source + secondary), but both displays draw the ONE routed
      // entry — drawing for the secondary too would land a second draw
      // on the source. Skip a secondary whose routed entry is the span
      // source (its own visit owns the drawn entry), like
      // `playlist_delete`'s span-shadow skip; a secondary persisted
      // rewrite above still stands.
      for (const monitorId of photoFallbackMonitorIds) {
        if (routedDrawId(monitorId) !== monitorId) continue;
        // Pinned refusal (captured pre-rewrite): swallowed like every
        // gated fallback here — no draw, no emit, the delete stands.
        if (pinnedDrawRefusalsBeforeDelete.has(monitorId)) continue;
        // Pre-rewrite previous runtime (captured above): a failed draw rolls
        // back silently (no changed emit, previous runtime restored) like
        // Rust `show_photo`, instead of succeeding empty over it.
        try { ensureNotUpdaterShutdown(); drawPhotoForMonitor(monitorId, previousRuntimesBeforeDelete.get(monitorId) ?? null); } catch { /* gated fallback: swallowed */ }
      }
      // Advance surviving-playlist displays to their next playable item; if none is
      // playable left, fall back to Photos like the backend does.
      // Span-shadowed secondaries are collected here and rewritten AFTER
      // the drawn entry's own advance lands (below): their persisted
      // source/activeWallpaperId recorded the deleted item at apply time,
      // and skipping them outright would resurrect it in their rows.
      const shadowedViaPlaylistAdvances: Array<{ monitorId: string; drawnId: string }> = [];
      for (const monitorId of viaPlaylistMonitorIds) {
        // Same drawn-entry grouping as the photo fallback above: a
        // span-shadowed secondary's advance would route onto (and draw
        // twice on) the span source entry its own visit already handled.
        const drawnId = routedDrawId(monitorId);
        if (drawnId !== monitorId) {
          shadowedViaPlaylistAdvances.push({ monitorId, drawnId });
          continue;
        }
        const monitorNow = monitors.find((m) => m.monitorId === monitorId);
        const sourceNow = monitorNow?.activeSource;
        if (!monitorNow || !sourceNow || sourceNow.kind !== 'playlist') continue;
        const playlist = findPlaylistByTrimmedId(sourceNow.playlistId);
        const index = playlist ? firstPlayablePlaylistIndex(playlist) : -1;
        if (playlist && index >= 0) {
          // Spawn-point gated, failures swallowed (see the photo fallback above).
          try { ensureNotUpdaterShutdown(); showPlaylistItem(monitorId, playlist, index, false); } catch { /* gated fallback: swallowed */ }
        } else {
          // Capture the previous runtime BEFORE the PhotoApi rewrite below
          // (Rust `previous_before_rotate`): a failed fallback draw must roll
          // back silently over the still-showing runtime, not succeed empty.
          const previousBeforePhotoApi = previousNonPhotoRuntime(monitorId, routedApplyId(monitorId, true));
          playlistIndexByMonitor.delete(monitorId);
          monitors = monitors.map((m) => (m.monitorId === monitorId
            ? { ...m, activeSource: { kind: 'photo_api' } as WallpaperSource, activeWallpaperId: null } : m));
          // Pinned refusal (captured pre-rewrite, above): swallowed —
          // no draw, no emit; the persisted PhotoApi rewrite stands.
          if (!pinnedDrawRefusalsBeforeDelete.has(monitorId)) {
            try { ensureNotUpdaterShutdown(); drawPhotoForMonitor(monitorId, previousBeforePhotoApi); } catch { /* gated fallback: swallowed */ }
          }
        }
      }
      // Span-shadowed secondaries: mirror the drawn entry's post-advance
      // persisted fields (and playlist position) onto the secondary's own
      // entry, exactly as a routed apply recorded both entries — without
      // this the secondary's row keeps the deleted wallpaper id under its
      // playlist source after its drawn entry advanced past it.
      for (const { monitorId, drawnId } of shadowedViaPlaylistAdvances) {
        const drawnEntry = monitors.find((m) => m.monitorId === drawnId);
        if (!drawnEntry) continue;
        const drawnSource = drawnEntry.activeSource;
        const drawnWallpaperId = drawnEntry.activeWallpaperId;
        monitors = monitors.map((m) => (m.monitorId === monitorId
          ? { ...m, activeSource: drawnSource, activeWallpaperId: drawnWallpaperId } : m));
        const drawnIndex = playlistIndexByMonitor.get(drawnId);
        if (drawnIndex) playlistIndexByMonitor.set(monitorId, { ...drawnIndex });
        else playlistIndexByMonitor.delete(monitorId);
      }
      return null;
    },
    // --- Monitor, Playback & Property Customization ---
    // IPC-style copies: entries (and their nested sources) must not alias
    // the live monitor rows.
    monitors_list: () => monitorsForRead().map((m) => structuredClone(m)),
    monitor_apply_wallpaper: (args) => {
      // Serde type/shape checks (monitorId type + source enum below) run
      // BEFORE the updater gate, like Rust deserialization precedes the
      // command body; the gate itself still precedes `validate_monitor_id`.
      if (typeof args.monitorId !== 'string') throw new Error('monitor_apply_wallpaper: monitorId must be a string');
      const monitorId = args.monitorId;
      // Validate everything before mutating any monitor, like the backend.
      // Serde seq form is ACCEPTED (internally-tagged enum): `[kind]` for the
      // unit variants (photo_api/none) and `[kind, id]` for the struct
      // variants (workshop/playlist) — exact arity, and a hole/null id
      // rejects like a wrong-typed field. The map form is read through the
      // JSON-drop snapshot (own keys only).
      const rawSource: unknown = args.source;
      let source: WallpaperSource;
      if (Array.isArray(rawSource)) {
        // Captured length SINGLE read: the arity verdicts and the gated
        // element reads below all use this one length — a per-read-varying
        // length getter must not pair one read's verdict with another's.
        const sourceLength = rawSource.length;
        const kind: unknown = sourceLength > 0 ? rawSource[0] : undefined;
        if (kind === 'photo_api' || kind === 'none') {
          if (sourceLength !== 1) throw new Error('Invalid wallpaper source');
          source = { kind };
        } else if (kind === 'workshop' || kind === 'playlist') {
          const id: unknown = sourceLength === 2 ? rawSource[1] : undefined;
          if (sourceLength !== 2 || typeof id !== 'string') throw new Error('Invalid wallpaper source');
          source = kind === 'workshop' ? { kind, wallpaperId: id } : { kind, playlistId: id };
        } else {
          throw new Error('Invalid wallpaper source');
        }
      } else if (rawSource && typeof rawSource === 'object') {
        const snap = jsonObjectSnapshot(rawSource as Record<string, unknown>);
        if (snap.kind === 'photo_api' || snap.kind === 'none') {
          source = { kind: snap.kind };
        } else if (snap.kind === 'workshop') {
          // Serde parity with the seq form: a non-string (or missing) id fails
          // deserialization as `Invalid wallpaper source` BEFORE any monitor
          // validation/lookup — never cast through to a downstream lookup error.
          if (typeof snap.wallpaperId !== 'string') throw new Error('Invalid wallpaper source');
          source = { kind: 'workshop', wallpaperId: snap.wallpaperId };
        } else if (snap.kind === 'playlist') {
          if (typeof snap.playlistId !== 'string') throw new Error('Invalid wallpaper source');
          source = { kind: 'playlist', playlistId: snap.playlistId };
        } else {
          throw new Error('Invalid wallpaper source');
        }
      } else {
        throw new Error('Invalid wallpaper source');
      }
      ensureNotUpdaterShutdown();
      // Rust `monitor_apply_wallpaper` runs `validate_monitor_id` BEFORE the
      // liveness check: a blank/>256-byte id is `Invalid monitor id`, never
      // "not connected" (the liveness lookup would miss it either way).
      if (!rustTrim(monitorId) || new TextEncoder().encode(monitorId).length > 256) {
        throw new Error('Invalid monitor id');
      }
      if (!monitors.some((m) => m.monitorId === monitorId)) {
        throw new Error(`Monitor '${monitorId}' is not connected`);
      }
      if (source.kind === 'workshop') {
        const target = findWallpaper(source.wallpaperId);
        // The mock platform is mac-shaped: a Windows-only wallpaper cannot apply here
        // (backend OS-support check, before the trust check).
        if (target.windowsOnly) {
          throw new Error(`'${target.title}' is a Windows-only Application wallpaper`);
        }
        // Mirror the backend choke point + spawn re-hash: an Application
        // wallpaper's program refuses to run until the user trusted it via
        // application_set_trusted, and the trust is re-verified against the
        // CURRENT full fingerprint immediately before spawn — a changed
        // executable (different path/file than the reviewed fingerprint)
        // refuses instead of launching under the stale consent.
        if (target.type === 'application') {
          // Backend parity: the spawn-gate trust lookup keys on the VERBATIM
          // caller spelling (`source.wallpaperId` as passed to this apply,
          // before the canonicalization to the stored row below), matching
          // `application_trust_key` — a trust recorded under the canonical
          // spelling must not satisfy a padded-spelling apply, and vice versa.
          const trustedFingerprint = trustedApplications.get(source.wallpaperId);
          if (trustedFingerprint === undefined) {
            throw new Error(`Application wallpaper '${target.title}' has not been trusted to run its program yet`);
          }
          if (trustedFingerprint !== fullMockFingerprint(target)) {
            throw new Error('Application wallpaper executable changed since it was trusted');
          }
        }
        // Span routing: a Scene (GPU) apply for a secondary INSTALLS on the
        // span-source entry, and the applied source is recorded on the
        // requested entry too (Rust persisted source for the logical
        // monitor, used for restore after un-spanning) — `monitors_list`
        // reports the DRAWN entry's source, never the secondary's own.
        // Web/Video/Application applies stay per-display. The changed
        // payload emits the REQUESTED id (Rust emits the apply target,
        // never the routed source).
        const effectiveMonitorId = routedApplyId(monitorId, target.type === 'scene');
        // Canonicalize the recorded source to the resolved stored row: a
        // padded apply id trim-resolves for the lookup, and the persisted
        // source/active id name the stored spelling (never the padded one).
        source = { kind: 'workshop', wallpaperId: target.wallpaperId };
        // A direct Workshop apply replaces the photo runtime on this display.
        // Retire/clear the REQUESTED monitor's photo assignment (Rust
        // clears the logical monitor's row), not the routed span-source
        // entry's — span routing moves the INSTALL, not the assignment.
        retireDisplayPhoto(monitorId);
        currentByMonitor = { ...currentByMonitor, [monitorId]: null };
        // Span routing to a pinned target: a Scene install routes to the
        // span source ONLY — the pinned target's own entry stays intact
        // (its Web/Video/Application runtime is what it keeps presenting),
        // so it gets no spurious `wallpaper://loaded` for this install.
        const requestedEntry = monitors.find((m) => m.monitorId === monitorId);
        const requestedPinned = effectiveMonitorId !== monitorId && !!requestedEntry && isNativePinnedMonitor(requestedEntry);
        stashClobberedSpanSource(effectiveMonitorId, monitorId, { activeSource: source, activeWallpaperId: target.wallpaperId });
        monitors = monitors.map((m) => m.monitorId === effectiveMonitorId || (m.monitorId === monitorId && !requestedPinned)
          ? { ...m, activeSource: source, activeWallpaperId: target.wallpaperId } : m);
        clearEmptyPhotoRuntimes(effectiveMonitorId, monitorId);
        playlistIndexByMonitor.delete(effectiveMonitorId);
        playlistIndexByMonitor.delete(monitorId);
        emitEvent('wallpaper://changed', { monitorId, source: safeClone(source), currentItem: safeClone(resolveWallpaperForRead(target)), transitionUsed: settings.transitionType });
        emitLoadedForPresenting(effectiveMonitorId, target.wallpaperId);
        noteSpanUnsupportedInstall(monitorId, target.wallpaperId);
        return null;
      }
      if (source.kind === 'playlist') {
        const playlist = findPlaylistByTrimmedId(source.playlistId);
        if (!playlist) throw new Error(`Playlist '${source.playlistId}' not found`);
        if (playlist.items.length === 0) throw new Error(`Playlist '${playlist.name}' has no items`);
        const index = firstPlayablePlaylistIndex(playlist);
        if (index < 0) {
          const anyAllowed = playlist.items.some((item) => playlistItemAllowed(playlist, item));
          throw new Error(anyAllowed
            ? `Playlist '${playlist.name}' has no playable items`
            : `Playlist '${playlist.name}' has no items allowed by its mode`);
        }
        // Span routing keys on the first playable item's kind inside
        // `showPlaylistItem` (photo draw/Scene land on the span source, a
        // pinned item stays); pass the LOGICAL target like Rust — the
        // position, both source records, and the changed payload key on it.
        showPlaylistItem(monitorId, playlist, index, false);
        return null;
      }
      // photo_api shows the current photo; none shows no wallpaper (currentItem null,
      // never a stale photo misresolved as the item for a playlist/none apply) — and a
      // none apply clears the on-screen photo for this display outright.
      // Span routing: a photo_api apply lands on the span source (a `none`
      // apply is not GPU and stays on the target, like Rust).
      const effectiveMonitorId = routedApplyId(monitorId, source.kind === 'photo_api');
      // Rollback previous for a failed photo draw, captured BEFORE the
      // source record below rewrites the requested/landed entries (Rust
      // `previous_before_rotate`): pinned target, else routed non-Photo, else
      // target non-Photo — from the entries this apply is replacing.
      const previousBeforeApply = source.kind === 'photo_api'
        ? previousNonPhotoRuntime(monitorId, effectiveMonitorId)
        : null;
      // Snapshot BOTH entries this apply is about to overwrite, BEFORE the
      // rewrite below: a failed draw's rollback restores every overwritten
      // entry, not just the requested monitor's.
      const entriesBeforeApply = new Map(
        [...new Set([monitorId, effectiveMonitorId])].flatMap((id) => {
          const entry = monitors.find((m) => m.monitorId === id);
          return entry ? [[id, { activeSource: entry.activeSource, activeWallpaperId: entry.activeWallpaperId }] as const] : [];
        }),
      );
      // Pinned guard BEFORE the rewrite: the rewrite to photo_api/null
      // below would destroy the pinned evidence `rotate`'s guard keys on,
      // letting a pinned secondary's draw land on (and clobber) the span
      // source. Refuse like Rust with every entry untouched; when routing
      // lands on the monitor itself the draw replaces its own runtime.
      if (source.kind === 'photo_api') {
        const refusal = pinnedDrawRefusal(monitorId, effectiveMonitorId);
        if (refusal) throw new Error(refusal);
      }
      if (source.kind === 'none') {
        retireDisplayPhoto(effectiveMonitorId);
        currentByMonitor = { ...currentByMonitor, [effectiveMonitorId]: null };
        clearEmptyPhotoRuntime(effectiveMonitorId);
      }
      // Record the source on the requested entry (Rust persisted source)
      // and on the landed entry when routed (its runtime is what draws).
      stashClobberedSpanSource(effectiveMonitorId, monitorId, { activeSource: source, activeWallpaperId: null });
      monitors = monitors.map((m) => m.monitorId === monitorId || m.monitorId === effectiveMonitorId
        ? { ...m, activeSource: source, activeWallpaperId: null } : m);
      // Playlist positions captured BEFORE the deletes below: a failed
      // photo draw rolls the entries back to their pre-apply fields (which
      // may name a playlist source again), so its rollback must also
      // restore the positions this apply deleted — otherwise the restored
      // playlist display has no position to advance from.
      const playlistIndexesBeforeApply = new Map<string, { playlistId: string; index: number }>();
      for (const id of new Set([monitorId, effectiveMonitorId])) {
        const existingIndex = playlistIndexByMonitor.get(id);
        if (existingIndex) playlistIndexesBeforeApply.set(id, existingIndex);
      }
      playlistIndexByMonitor.delete(effectiveMonitorId);
      playlistIndexByMonitor.delete(monitorId);
      // Backend `show_photo`: with no photo currently assigned (e.g. restored after a
      // Workshop/none apply cleared it), or with a current photo in the wrong
      // orientation (skipping on), a photo_api apply draws a matching one instead
      // of leaving the display empty / mismatched. The assignment keys on the
      // requested (carrier) monitor; orientation keys on the logical display.
      if (source.kind === 'photo_api' && !photoMatchesMonitorOrientation(currentPhotoForMonitor(monitorId), monitorId)) {
        // The rollback previous was captured before the source record above.
        const previous = previousBeforeApply;
        const currentAny = currentPhotoForMonitor(monitorId);
        try {
          rotate(monitorId, true); // lands routed; emits changed + loaded itself (requested id)
          return null;
        } catch (error) {
          if (currentAny) {
            // `current_any` fallback: re-show the assigned photo (any
            // orientation) and succeed.
            emitEvent('wallpaper://changed', { monitorId, source: safeClone(source), currentItem: safeClone(currentAny), transitionUsed: settings.transitionType });
            clearEmptyPhotoRuntime(effectiveMonitorId);
            emitLoadedForPresenting(effectiveMonitorId, null);
            return null;
          }
          if (previous) {
            // Rollback + error (Rust `show_photo`): restore EVERY entry
            // this apply overwrote (requested and routed) to its
            // pre-rewrite fields — the requested monitor's previous source
            // included — and surface the draw error instead of succeeding
            // empty over a Scene/pinned runtime.
            monitors = monitors.map((m) => {
              const snapshot = entriesBeforeApply.get(m.monitorId);
              if (snapshot) return { ...m, activeSource: snapshot.activeSource, activeWallpaperId: snapshot.activeWallpaperId };
              return m.monitorId === monitorId
                ? { ...m, activeSource: previous.activeSource, activeWallpaperId: previous.activeWallpaperId } : m;
            });
            // The rollback restored the pre-apply sources: restore the
            // playlist positions deleted above to match them.
            for (const [id, existingIndex] of playlistIndexesBeforeApply) {
              playlistIndexByMonitor.set(id, existingIndex);
            }
            clearEmptyPhotoRuntimes(effectiveMonitorId, monitorId);
            throw error;
          }
          // No fallback and no previous runtime: empty Photo{None} change, Ok.
          // Changed only — nothing presented, so no loaded.
          markEmptyPhotoRuntime(effectiveMonitorId);
          emitEvent('wallpaper://changed', { monitorId, source: safeClone(source), currentItem: null, transitionUsed: settings.transitionType });
          return null;
        }
      }
      const item = source.kind === 'photo_api' ? currentPhotoForMonitor(monitorId) : null;
      // Rust `show_no_wallpaper` always reports `crossfade` as the transition
      // used (it hands the display back to the system wallpaper); only the
      // photo_api fall-through uses the global setting. The changed payload
      // carries the apply TARGET id, never the routed source entry.
      emitEvent('wallpaper://changed', { monitorId, source: safeClone(source), currentItem: safeClone(item), transitionUsed: source.kind === 'none' ? 'crossfade' : settings.transitionType });
      // Loaded only when something actually presents: a `none` apply (and an
      // empty Photo{None}) hands the display back to the system wallpaper —
      // changed only, no loaded, like Rust.
      if (item) {
        clearEmptyPhotoRuntime(effectiveMonitorId);
        emitLoadedForPresenting(effectiveMonitorId, null);
      }
      return null;
    },
    wallpaper_set_lock_screen: (args) => {
      // Mirror the backend command: `monitor_id: String` (serde type first),
      // `validate_monitor_id` (Rust-trim non-blank, ≤256 bytes), the display
      // must be live, and it must have a still preview to publish.
      if (typeof args.monitorId !== 'string') throw new Error('Invalid monitor id');
      const monitorId = args.monitorId;
      if (!rustTrim(monitorId) || new TextEncoder().encode(monitorId).length > 256) {
        throw new Error('Invalid monitor id');
      }
      const monitor = monitors.find((m) => m.monitorId === monitorId);
      if (!monitor) throw new Error(`Monitor '${monitorId}' is not connected`);
      // Span capture: the still comes from the entry this display actually
      // draws (the span source in span mode), not its own shadowed entry —
      // a spanned secondary's own runtime may be empty/stale while the
      // shown wallpaper lives on the source (Rust `capture_route`).
      const captureId = routedDrawId(monitorId);
      const captureMonitor = monitors.find((m) => m.monitorId === captureId) ?? monitor;
      const activeWallpaper = captureMonitor.activeWallpaperId
        ? wallpapers.find((w) => w.wallpaperId === captureMonitor.activeWallpaperId)
        : undefined;
      // Photo still from the DRAWN runtime (Rust `capture_source_locked`
      // reads the routed entry's installed Photo runtime): spanned draws
      // ASSIGN under the REQUESTED carrier, not the span source's, so the
      // source carrier alone misses (or stale-reads) the drawn photo.
      // Capture from the requested carrier first, then the drawn entry's
      // own carrier, then any other carrier sharing this drawn entry.
      const drawnCarriers = [
        currentPhotoForMonitor(monitorId),
        currentPhotoForMonitor(captureId),
        ...monitors
          .filter((m) => routedDrawId(m.monitorId) === captureId)
          .map((m) => currentPhotoForMonitor(m.monitorId)),
      ];
      // Empty-runtime source: the routed entry's installed runtime is a
      // Photo{None} (see `emptyPhotoRuntimeEntries`) — Rust's capture
      // reads that empty runtime and fails no-still, even when a stale
      // assignment still sits on a carrier. Consult the empty set for
      // the capture entry before any carrier still is considered.
      const captureIsEmptyPhotoRuntime = !activeWallpaper && emptyPhotoRuntimeEntries.has(captureId);
      const stillPath = captureIsEmptyPhotoRuntime
        ? null
        : activeWallpaper
          ? activeWallpaper.previewPath || null
          : (drawnCarriers.find((p) => p?.filePath)?.filePath || null);
      if (!stillPath) throw new Error('This wallpaper has no preview image to use as a still');
      return null;
    },
    monitor_update_property: (args) => {
      // Backend `validate_property_update`: Rust-trimmed key of 1-128 chars, and a
      // bounded scalar value only (string ≤4096 chars, finite number within f32
      // range, or boolean) — validated before the wallpaper lookup, stored trimmed.
      // Serde parity: `prop_key: String` — a non-string key rejects instead of
      // being String()-coerced into a valid trimmed key.
      if (typeof args.propKey !== 'string') throw new Error('Property key must be 1-128 characters');
      const key = rustTrim(args.propKey);
      if (!key || [...key].length > 128) throw new Error('Property key must be 1-128 characters');
      const value = args.propValue;
      const valueOk = typeof value === 'boolean'
        || (typeof value === 'string' && [...value].length <= 4096)
        || (typeof value === 'number' && Number.isFinite(value) && Math.abs(value) <= 3.4028234663852886e38);
      if (!valueOk) {
        throw new Error(typeof value === 'string'
          ? 'Property value is too long'
          : 'Property value must be a string, number or boolean');
      }
      const w = findWallpaper(args.wallpaperId);
      wallpapers = wallpapers.map((x) =>
        x === w ? { ...x, userProperties: { ...x.userProperties, [key]: value } } : x
      );
      return null;
    },
    monitor_update_adjustments: (args) => {
      // Serde deserializes the adjustments argument before the command body
      // runs, so a wrong-typed field rejects before the wallpaper lookup.
      const adjustments = sanitizeAdjustments(args.adjustments);
      const w = findWallpaper(args.wallpaperId);
      wallpapers = wallpapers.map((x) => (x === w ? { ...x, adjustments } : x));
      // An explicit write stores a real fitMode: reads keep it from now on.
      fitModeUnsetWallpaperIds.delete(w.wallpaperId);
      return null;
    },
    wallpaper_save_preset: (args) => {
      // Backend `db::save_preset`: Rust-trimmed name must be 1–128 chars, validated
      // before the wallpaper lookup and stored trimmed.
      const presetName = rustTrim(typeof args.presetName === 'string' ? args.presetName : '');
      if (!presetName || [...presetName].length > 128) {
        throw new Error('Preset name must be 1-128 characters');
      }
      const w = findWallpaper(args.wallpaperId);
      const preset: WallpaperPreset = {
        presetId: newMockId('preset'),
        wallpaperId: w.wallpaperId,
        name: presetName,
        properties: { ...w.userProperties },
        // Backend `save_preset` snapshots the read-resolved adjustments.
        adjustments: { ...resolveWallpaperForRead(w).adjustments },
      };
      presets.push(preset);
      presetCreatedAtById.set(preset.presetId, Date.now());
      return structuredClone(preset);
    },
    wallpaper_list_presets: () => {
      // Backend `list_presets`: `ORDER BY created_at, preset_id` (BINARY id
      // order) per wallpaper — insertion order would place `…-9` before
      // `…-10` for same-millisecond saves, the reverse of the backend.
      const byWallpaper: Record<string, WallpaperPreset[]> = {};
      const ordered = [...presets].sort((a, b) =>
        ((presetCreatedAtById.get(a.presetId) ?? 0) - (presetCreatedAtById.get(b.presetId) ?? 0))
        || (a.presetId < b.presetId ? -1 : a.presetId > b.presetId ? 1 : 0));
      for (const preset of ordered) (byWallpaper[preset.wallpaperId] ??= []).push(preset);
      // The backend returns a `BTreeMap<String, …>`: keys serialize in
      // sorted (BINARY) order, whatever order presets were saved in.
      const sortedByWallpaper: Record<string, WallpaperPreset[]> = {};
      for (const wallpaperId of Object.keys(byWallpaper).sort((a, b) => (a < b ? -1 : a > b ? 1 : 0))) {
        sortedByWallpaper[wallpaperId] = byWallpaper[wallpaperId];
      }
      // Deep clone: preset rows (and their nested properties/adjustments)
      // must never alias the live preset store.
      return safeClone(sortedByWallpaper);
    },
    wallpaper_apply_preset: (args) => {
      // The wallpaper is required FIRST (backend `apply_preset` loads the
      // wallpaper row before the preset): an unknown wallpaper surfaces
      // the library error, not a preset-not-found error for a wallpaper
      // that does not exist.
      const resolvedWallpaper = findWallpaper(args.wallpaperId);
      // Trim-match the preset id (Rust trim, like the wallpaper-id resolve
      // above): prefer the exact stored spelling of the trimmed input, else
      // the first stored preset whose trimmed id matches. A non-string
      // presetId resolves nothing (the not-found error below).
      const trimmedPresetId = typeof args.presetId === 'string' ? rustTrim(args.presetId) : null;
      const preset = trimmedPresetId === null
        ? undefined
        : presets.find((p) => p.presetId === trimmedPresetId && p.wallpaperId === resolvedWallpaper.wallpaperId)
          ?? presets.find((p) => rustTrim(p.presetId) === trimmedPresetId && p.wallpaperId === resolvedWallpaper.wallpaperId);
      if (!preset) throw new Error(`Preset '${String(args.presetId)}' not found for '${String(args.wallpaperId)}'`);
      wallpapers = wallpapers.map((x) =>
        x.wallpaperId === preset.wallpaperId ? { ...x, userProperties: { ...preset.properties }, adjustments: { ...preset.adjustments } } : x
      );
      // The preset's stored adjustments carry an explicit fitMode now.
      fitModeUnsetWallpaperIds.delete(preset.wallpaperId);
      return null;
    },
    playback_set_paused: (args) => {
      // Serde parity: `paused: bool` — a missing/wrong-typed value rejects the
      // whole command before any validation or mutation (no Boolean() coercion).
      if (typeof args.paused !== 'boolean') throw new Error('playback_set_paused: paused must be a boolean');
      // `monitor_id: Option<String>`: a function/symbol value JSON-drops to
      // absent (None = every display), never a wrong-typed rejection.
      const monitorIdOption = optionArgValue(args.monitorId);
      if (monitorIdOption != null && typeof monitorIdOption !== 'string') throw new Error('playback_set_paused: monitorId must be a string');
      const monitorId = (monitorIdOption ?? null) as string | null;
      // Backend `apply_user_pause`: validate_monitor_id (non-blank, ≤256 bytes) and
      // the display must be live, before anything is persisted or emitted.
      if (monitorId !== null) {
        if (!rustTrim(monitorId) || new TextEncoder().encode(monitorId).length > 256) {
          throw new Error('Invalid monitor id');
        }
        if (!monitors.some((m) => m.monitorId === monitorId)) {
          throw new Error(`Monitor '${monitorId}' is not connected`);
        }
      }
      const paused = args.paused;
      monitors = monitors.map((m) => monitorId === null || m.monitorId === monitorId ? { ...m, userPaused: paused } : m);
      emitEvent('playback://pause-changed', { monitorId, paused });
      return null;
    },
    playback_next: (args) => {
      // Serde type check before the updater gate (Rust deserializes the
      // typed argument before the command body, gate included, runs).
      if (typeof args.monitorId !== 'string') throw new Error('playback_next: monitorId must be a string');
      ensureNotUpdaterShutdown();
      const monitor = monitors.find((m) => m.monitorId === args.monitorId);
      if (!monitor) throw new Error(`Monitor '${args.monitorId}' is not connected`);
      // Rust `next_on_monitor` reads the REQUESTED monitor's own persisted
      // source (never the span source's): a spanned secondary advances by
      // its own source kind, and the resulting draw installs on the routed
      // entry inside `rotate`/`showPlaylistItem`.
      if (monitor.activeSource.kind === 'workshop') throw new Error('This display shows a single wallpaper: nothing to advance');
      if (monitor.activeSource.kind === 'none') throw new Error('This display has no wallpaper: nothing to advance');
      // Backend `playback_next` returns `()` — advance, then return unit, not the item.
      if (monitor.activeSource.kind === 'photo_api') { rotate(monitor.monitorId); return null; }
      if (monitor.activeSource.kind !== 'playlist') throw new Error('This display has no wallpaper: nothing to advance');
      // Playlist: advance to the next playable item (wrapping), like the backend —
      // never a silent no-op success.
      const playlistId = monitor.activeSource.playlistId;
      const playlist = findPlaylistByTrimmedId(playlistId);
      if (!playlist) throw new Error('This playlist has nothing to advance');
      const len = playlist.items.length;
      const stored = playlistIndexByMonitor.get(monitor.monitorId);
      const playableAt = (idx: number) => {
        const item = playlist.items[idx];
        return !!item && playlistItemAllowed(playlist, item) && playlistItemPlayable(item);
      };
      // Backend semantics (`controls.rs::forced_next_can_advance` /
      // `rotation_action`): when a LIVE entry exists for this playlist, its
      // RAW index drives the advance — the search starts at `raw % len`
      // with NO in-range/playability gate on the raw item itself (an
      // edited/shrunk playlist can leave it out of bounds or pointing at an
      // item the mode/playability no longer allows), and the unchanged
      // comparison is against the raw index, not the wrapped one (so a
      // single playable Workshop item DOES advance from raw 99, but not
      // from raw 0). Only with no live entry does the seed fall back to
      // the first playable item, then advance from it.
      let current = -1;
      let unchangedIndex = -1;
      if (len > 0 && stored && stored.playlistId === playlistId) {
        current = ((stored.index % len) + len) % len;
        unchangedIndex = stored.index;
      } else if (len > 0) {
        const first = firstPlayablePlaylistIndex(playlist);
        current = first;
        unchangedIndex = first;
      }
      let next = -1;
      if (current >= 0) {
        for (let step = 1; step <= len; step += 1) {
          const idx = (current + step) % len;
          if (playableAt(idx)) { next = idx; break; }
        }
        if (next === unchangedIndex && playlist.items[next].kind === 'workshop') next = -1;
      }
      if (next < 0) {
        throw new Error('This playlist has nothing to advance');
      }
      showPlaylistItem(monitor.monitorId, playlist, next, true);
      return null;
    },

    monitor_set_volume: (args) => {
      if (typeof args.monitorId !== 'string') throw new Error('monitor_set_volume: monitorId must be a string');
      const monitorId = args.monitorId;
      // Serde parity FIRST: Tauri deserializes `volume: f32` BEFORE the body
      // runs, so a non-number volume fails deserialization ahead of the
      // body's `validate_monitor_id` — blank id + volume:'loud' surfaces the
      // serde volume TYPE error, never "Invalid monitor id". (The bounds
      // check stays in the body, after the id validation, like Rust.)
      if (typeof args.volume !== 'number') throw new Error('monitor_set_volume: volume must be a number');
      // Rust `monitor_set_volume` body order: `validate_monitor_id` (blank/
      // >256 bytes → `Invalid monitor id`) before the volume bounds check
      // and before the liveness lookup.
      if (!rustTrim(monitorId) || new TextEncoder().encode(monitorId).length > 256) {
        throw new Error('Invalid monitor id');
      }
      // Backend `volume: f32`: bounds-check (and store) the f32-rounded value, so a
      // double just outside 0..1 that rounds to exactly 1.0/0.0 in f32 is accepted.
      const volume = Math.fround(args.volume);
      if (!Number.isFinite(volume) || volume < 0 || volume > 1) throw new Error('Volume must be between 0 and 1');
      if (!monitors.some((m) => m.monitorId === monitorId)) throw new Error(`Monitor '${monitorId}' is not connected`);
      // Route to the entry actually drawn: on a spanned secondary the
      // audible runtime lives on the span source, whose volume governs —
      // persist/set BOTH entries (Rust `monitor_set_volume` does), so the
      // list (which resolves the routed entry) and a later un-span agree.
      const routedId = routedDrawId(monitorId);
      monitors = monitors.map((m) => (m.monitorId === monitorId || m.monitorId === routedId ? { ...m, volume } : m));
      return null;
    },

    // --- Playlists, Auto-Updater & Global Settings ---
    playlist_list: () => playlistsForRead(),
    playlist_save: (args) => {
      // Mirror the backend's save_playlist validation/clamping so the preview rejects
      // exactly what the real app would (and returns the normalized playlist).
      // Serde seq form is ACCEPTED: `[playlistId, name, mode, intervalSeconds,
      // items, transition]` in struct field order, missing trailing fields
      // taking their defaults (empty id, mixed mode, 900 interval, no items,
      // no transition). An explicit undefined/hole within the array length
      // serializes as null and rejects like a wrong-typed field below (the
      // Option `transition` excepted: null is None). Extra elements beyond
      // the 6 fields reject, like the other seq handlers.
      const playlistArg: unknown = args.playlist ?? {};
      // Seq-form single-read snapshot: the length is captured ONCE and
      // each element is read exactly ONCE into a plain local — a
      // per-read-varying/throwing element (or length) getter must not
      // pair one read's verdict with a second read's value.
      const playlistSeqLength = Array.isArray(playlistArg) ? playlistArg.length : 0;
      if (Array.isArray(playlistArg) && playlistSeqLength > 6) {
        throw new Error('Playlist must have at most 6 fields');
      }
      const playlistSeqElements: unknown[] = [];
      if (Array.isArray(playlistArg)) {
        for (let index = 0; index < 6; index += 1) {
          if (index >= playlistSeqLength) {
            playlistSeqElements.push(undefined);
          } else {
            const element: unknown = playlistArg[index];
            // JSON seq semantics: an explicit undefined/hole AND a
            // function/symbol element inside the array length serialize as
            // null (the Option `transition` then reads as None instead of
            // rejecting as a non-object).
            playlistSeqElements.push(
              typeof element === 'function' || typeof element === 'symbol'
                ? null : (element ?? null),
            );
          }
        }
      }
      const input = (Array.isArray(playlistArg)
        ? Object.fromEntries(
          (['playlistId', 'name', 'mode', 'intervalSeconds', 'items', 'transition'] as const)
            .map((key, index) => [key, playlistSeqElements[index]] as const)
            .filter(([, value]) => value !== undefined),
        )
        // Map form: JSON-drop snapshot (own keys only; a function/symbol
        // `playlistId`/`mode`/… drops like a missing field).
        : jsonObjectSnapshot(playlistArg as Record<string, unknown>)) as Partial<Playlist>;
      // Serde parity: `name`/`playlistId` are Rust Strings — a present non-string
      // (or a missing name) fails deserialization; never String()-coerce. The
      // backend then Rust-trims (NEL trims, FEFF kept), not JS trim.
      if (typeof input.name !== 'string') throw new Error('Playlist name must be a string');
      const name = rustTrim(input.name);
      if (input.playlistId !== undefined && typeof input.playlistId !== 'string') {
        throw new Error('Playlist id must be a string');
      }
      const trimmedPlaylistId = rustTrim(input.playlistId ?? '');
      // Serde validation (mode enum, interval type, transition shape)
      // runs BEFORE ALL body checks below (name/id lengths, item caps
      // and per-item body checks, items-empty / mode-allowed): Rust
      // deserializes the whole `Playlist` argument before the command
      // body runs, so a bogus mode/interval/transition surfaces its
      // serde error even on a playlist the body would reject anyway.
      // `mode: PlaylistMode` is an externally-tagged unit enum (string or
      // the `{"mixed": null}` map form); explicit null (incl. a JSON-dropped
      // seq element) rejects like the serde type error.
      const modeValue = input.mode === undefined ? undefined : unitEnumVariant(input.mode, ['photos_only', 'workshop_only', 'mixed']);
      if (input.mode !== undefined && !modeValue) {
        throw new Error(`Unknown playlist mode: ${String(input.mode)}`);
      }
      const mode = (modeValue ?? 'mixed') as Playlist['mode'];
      const rawInterval = input.intervalSeconds;
      if (rawInterval !== undefined
        && (typeof rawInterval !== 'number' || !Number.isFinite(rawInterval)
          || !Number.isInteger(rawInterval) || rawInterval < 0 || rawInterval >= 2 ** 64)) {
        throw new Error('Playlist intervalSeconds must be a non-negative integer');
      }
      const intervalSeconds = rawInterval === undefined || rawInterval === 0 ? (rawInterval === 0 ? 0 : 900)
        : Math.min(86400, Math.max(10, rawInterval));
      let transition = input.transition;
      const rawTransitionValue: unknown = input.transition;
      if (rawTransitionValue !== undefined && rawTransitionValue !== null) {
        // Serde parity (`PlaylistTransition`): both fields are required and typed
        // (`type: String`, `duration_seconds: f32`) with no defaults — a missing
        // or wrong-typed field (or a non-object transition) fails deserialization.
        // No String()/Number() coercion fallbacks; only AFTER the types check does
        // the backend canonicalize: legacy spellings map (`from_setting`), unknown
        // type strings fall back to liquid_glass, and the duration clamps
        // (non-finite → 1.2, the db::save_playlist clamp).
        if (typeof rawTransitionValue !== 'object') {
          throw new Error('Playlist transition must be an object');
        }
        // Serde seq form is ACCEPTED: `[type, durationSeconds]` in field order
        // (both required — a missing/short seq fails the type checks below);
        // extra elements beyond the 2 fields reject like the other seq handlers.
        // The length is captured ONCE and gates both index reads — a
        // per-read-varying length getter must not pair the arity verdict
        // with a read beyond the captured bound.
        const transitionLength = Array.isArray(rawTransitionValue) ? rawTransitionValue.length : 0;
        if (Array.isArray(rawTransitionValue) && transitionLength > 2) {
          throw new Error('Playlist transition must have at most 2 fields');
        }
        const rawTransition = (Array.isArray(rawTransitionValue)
          ? {
            type: transitionLength > 0 ? rawTransitionValue[0] : undefined,
            durationSeconds: transitionLength > 1 ? rawTransitionValue[1] : undefined,
          }
          // Map form: JSON-drop snapshot (own keys only; a function/symbol
          // field drops like a missing one and fails the type check below).
          : jsonObjectSnapshot(rawTransitionValue as Record<string, unknown>)) as Record<string, unknown>;
        if (typeof rawTransition.type !== 'string') {
          throw new Error('Playlist transition type must be a string');
        }
        if (typeof rawTransition.durationSeconds !== 'number') {
          throw new Error('Playlist transition durationSeconds must be a number');
        }
        // NaN/±Infinity duration rejects the WHOLE save (no f32 value exists
        // for them on the wire) instead of clamping to the 1.2 default below —
        // finite-but-huge values still take the rounding-boundary path.
        if (!Number.isFinite(rawTransition.durationSeconds)) {
          throw new Error('Playlist transition durationSeconds must be a number');
        }
        const alias: Record<string, TransitionType> = {
          smooth_crossfade: 'crossfade',
          liquid_glass_morph: 'liquid_glass',
        };
        const types = ['crossfade', 'blur_dissolve', 'liquid_glass'];
        const mappedType = alias[rawTransition.type] ?? rawTransition.type;
        const duration = rawTransition.durationSeconds;
        transition = {
          type: (types.includes(mappedType) ? mappedType : 'liquid_glass') as TransitionType,
          // f32 semantics: at/beyond the rounding boundary (f32::MAX + 2^103) reads
          // as non-finite -> 1.2f32, not clamped; below it the f32-rounded
          // value clamps between the f32 bounds 0.3f32..=3.0f32.
          durationSeconds: Number.isFinite(duration) && Math.abs(duration) < F32_MAX_ROUNDING_BOUNDARY
            ? Math.min(3, Math.max(Math.fround(0.3), Math.fround(duration))) : Math.fround(1.2),
        };
      }
      // Body checks (backend db::save_playlist order): name and
      // playlist-id lengths first, then the item checks below.
      if (!name || [...name].length > 128) throw new Error('Playlist name must be 1-128 characters');
      if ([...trimmedPlaylistId].length > 512) throw new Error('Playlist id is too long');
      // Serde parity (backend `Playlist`/`PlaylistItem`/`PlaylistMode` shapes):
      // unknown item kinds, bogus modes and fractional/string/negative
      // intervals fail deserialization — reject instead of coercing. A
      // missing `items`/`mode`/`intervalSeconds` still takes its serde default.
      if (input.items !== undefined && !Array.isArray(input.items)) {
        throw new Error('Playlist items must be an array');
      }
      const rawItems = Array.isArray(input.items) ? input.items : [];
      // Loop bound captured ONCE: the cap verdict, its message, and the
      // by-index loop below all use this one length read — a
      // per-read-varying length getter must not move the bound mid-loop.
      const rawItemsLength = rawItems.length;
      if (rawItemsLength > 1000) throw new Error(`Playlist has too many items (${rawItemsLength} > 1000)`);
      // Checked BY INDEX, not `.map`: a sparse hole serializes as null on
      // the wire and must reject — `.map` would skip it, leaving a hole.
      const items: Playlist['items'] = [];
      for (let i = 0; i < rawItemsLength; i += 1) {
        const rawItem: unknown = rawItems[i] ?? null;
        if (Array.isArray(rawItem)) {
          // Serde seq form (internally-tagged enum): `[kind]` for the unit
          // photo_api_draw variant and `[kind, wallpaperId]` for workshop —
          // exact arity; a hole/null/function/symbol element serializes as
          // null and rejects like a wrong-typed field. The length is
          // captured ONCE and gates every read below.
          const rawItemLength = rawItem.length;
          const kindValue: unknown = rawItemLength > 0 ? rawItem[0] : undefined;
          const kind = (kindValue === undefined || typeof kindValue === 'function' || typeof kindValue === 'symbol')
            ? null : kindValue;
          if (kind === 'photo_api_draw') {
            if (rawItemLength !== 1) throw new Error('Playlist photo_api_draw items must have exactly one field');
            items.push({ kind: 'photo_api_draw' as const });
            continue;
          }
          if (kind === 'workshop') {
            const idValue: unknown = rawItemLength === 2 ? rawItem[1] : undefined;
            if (rawItemLength !== 2 || typeof idValue !== 'string') {
              throw new Error('Playlist Workshop items need a wallpaper id');
            }
            const wallpaperId = rustTrim(idValue);
            if (!wallpaperId) throw new Error('Playlist Workshop items need a wallpaper id');
            if ([...wallpaperId].length > 512) throw new Error('Playlist item id is too long');
            items.push({ kind: 'workshop' as const, wallpaperId });
            continue;
          }
          throw new Error(`Unknown playlist item kind: ${String(kind)}`);
        }
        if (!rawItem || typeof rawItem !== 'object') throw new Error('Playlist items must be objects');
        // Map form: JSON-drop snapshot (own keys only; a function/symbol
        // `kind`/`wallpaperId` drops like a missing field).
        const item = jsonObjectSnapshot(rawItem as Record<string, unknown>);
        if (item.kind === 'workshop') {
          if (typeof item.wallpaperId !== 'string') throw new Error('Playlist Workshop items need a wallpaper id');
          const wallpaperId = rustTrim(item.wallpaperId);
          if (!wallpaperId) throw new Error('Playlist Workshop items need a wallpaper id');
          if ([...wallpaperId].length > 512) throw new Error('Playlist item id is too long');
          items.push({ kind: 'workshop' as const, wallpaperId });
          continue;
        }
        if (item.kind === 'photo_api_draw') {
          items.push({ kind: 'photo_api_draw' as const });
          continue;
        }
        throw new Error(`Unknown playlist item kind: ${String(item.kind)}`);
      }
      // Body checks (after the serde mode/interval/transition validation
      // above): at least one item, and at least one item its mode allows.
      if (items.length === 0) throw new Error('Playlist must contain at least one item');
      const allowed = items.some((item) =>
        !(mode === 'photos_only' && item.kind === 'workshop') && !(mode === 'workshop_only' && item.kind === 'photo_api_draw'));
      if (!allowed) throw new Error('Playlist has no items its mode allows');
      const playlist: Playlist = {
        playlistId: trimmedPlaylistId || newMockId('playlist'),
        name,
        mode,
        intervalSeconds,
        items,
        ...(transition ? { transition } : {}),
      };
      // Keep the stored list in backend read order (`name COLLATE NOCASE,
      // playlist_id`): re-sorting here preserves the saved playlist's sorted
      // position instead of moving an updated playlist to the end.
      playlists = [...playlists.filter((p) => rustTrim(p.playlistId) !== playlist.playlistId), playlist]
        .sort(comparePlaylistsForRead);
      return structuredClone(playlist);
    },
    // IPC-style copy: callers must never alias (and mutate) the live
    // backend settings object through the returned reference.
    settings_get: () => structuredClone(settings),
    settings_update: (args) => {
      // Mirror merge_settings_patch + sanitize_settings: unknown keys ignored, wrong
      // types rejected, overlong/duplicate/invalid hotkeys reject the whole update.
      const patch = args.settings as Record<string, unknown> | null;
      if (!patch || typeof patch !== 'object' || Array.isArray(patch)) {
        throw new Error('settings must be an object');
      }
      const integerKeys = new Set(['rotationIntervalSeconds', 'maxPhotoCacheBytes', 'photoDownloadsPerDay']);
      const merged: AppSettings = { ...settings };
      for (const [key, value] of Object.entries(patch)) {
        if (!Object.hasOwn(settings, key)) continue;
        // JSON semantics: an undefined patch value is dropped by serialization
        // (incl. fpsCap / photoCaptionByMonitor), so the key is skipped entirely
        // instead of overwriting the stored value with undefined. Function and
        // symbol values drop the same way.
        if (value === undefined || typeof value === 'function' || typeof value === 'symbol') continue;
        const current = settings[key as keyof AppSettings];
        if (key === 'fpsCap') {
          // Backend `fps_cap` is a serde_json::Value: any JSON value deserializes
          // and `sanitize_settings` maps anything but 30/60/120/'display_native'
          // to 60. Never reject bool/null/object/array here.
        } else if (key === 'photoCaptionByMonitor') {
          // Backend deserializer (`deserialize_any`): null, scalar and
          // array forms all read as an empty map (the seq/scalar visitor
          // arms drain to `BTreeMap::new()`) instead of rejecting the
          // whole settings object.
          if (value === null || !value || typeof value !== 'object' || Array.isArray(value)) {
            (merged as unknown as Record<string, unknown>)[key] = {};
            continue;
          }
          // Backend `PhotoCaptionParts` fields are `#[serde(default)]`: a missing part
          // defaults to false (unknown parts are dropped); a present non-boolean
          // still rejects the whole update, like the serde type error would.
          const normalizedByKey = new Map<string, { time: boolean; album: boolean; exif: boolean }>();
          // The patch reaches the backend as a `serde_json::Value` BTreeMap
          // (sorted RAW keys, no `preserve_order`), so the deserializer
          // caps/dedupes in sorted-raw-key order — sort by code point here
          // to simulate that Value order, never JS wire order.
          const captionEntries = [...Object.entries(value as Record<string, unknown>)]
            .sort(([a], [b]) => compareCodePoints(a, b));
          // The Rust deserializer (`de_photo_caption_by_monitor`) reads each
          // KEY first and parses the value only for keys that pass the
          // sanitize rules; invalid-key entries are skipped via `IgnoredAny`,
          // so bogus parts under them cannot reject the whole update. Mirror
          // that pre-filter here, in sorted-raw-key order: Rust-trim the key, then skip
          // keys blank after trimming, keys with control characters (Rust
          // `char::is_control`: C0/C1 only) after trimming, and keys over
          // 256 CODE POINTS after trimming — all WITHOUT validating their
          // parts. Trimmed duplicates dedupe to one entry: the FIRST valid
          // occurrence in sorted-raw-key order wins (later duplicates are
          // skipped via IgnoredAny, unvalidated). The 64 cap counts
          // DISTINCT valid trimmed keys in that order; a NEW distinct key past the cap skips
          // WITHOUT validating its parts. Entries whose parts JSON-drop
          // (undefined/function/symbol) never reach the wire, so they do
          // not consume a cap slot either. Valid in-cap entries keep the
          // full part validation below.
          const trimmedCaptionKey = (k: string): string | null => {
            const trimmed = rustTrim(k);
            return trimmed && [...trimmed].length <= 256 && !/[\u0000-\u001f\u007f-\u009f]/.test(trimmed)
              ? trimmed : null;
          };
          for (const [monitorId, parts] of captionEntries) {
            const trimmedKey = trimmedCaptionKey(monitorId);
            if (!trimmedKey) continue;
            // JSON semantics: an undefined caption entry serializes away (key
            // dropped), so the monitor simply has no caption entry after the merge.
            // A function/symbol ENTRY value drops the same way (entry-level,
            // before the must-be-object validation below).
            if (parts === undefined || typeof parts === 'function' || typeof parts === 'symbol') continue;
            // Rust deserializer: trimmed duplicates are skipped via IgnoredAny
            // (first valid occurrence wins, value unvalidated).
            if (normalizedByKey.has(trimmedKey)) continue;
            if (normalizedByKey.size >= 64) continue;
            let normalizedParts: { time: boolean; album: boolean; exif: boolean };
            if (Array.isArray(parts)) {
              // Serde seq form: `[time?, album?, exif?]` in field order, missing
              // trailing parts default false; present non-booleans (or extra
              // elements) reject like the serde type error would. JSON semantics:
              // an explicit undefined/hole WITHIN the array length serializes as
              // null and rejects (Array.from materializes holes as undefined).
              // Read the elements ONCE into a local snapshot and validate +
              // store that same snapshot: re-reading `parts[i]` for the
              // construction would pair a per-read-varying element getter's
              // second read with the first read's validation verdict.
              const partValues = Array.from(parts);
              // Arity comes from the Array.from SNAPSHOT length (the one
              // length read that produced `partValues`), never a second
              // `parts.length` read a varying getter could move.
              if (partValues.length > 3 || partValues.some((part) => typeof part !== 'boolean')) {
                throw new Error('Invalid settings: photoCaptionByMonitor values need boolean time/album/exif');
              }
              normalizedParts = { time: partValues[0] === true, album: partValues[1] === true, exif: partValues[2] === true };
            } else {
              if (!parts || typeof parts !== 'object') {
                throw new Error('Invalid settings: photoCaptionByMonitor values must be objects');
              }
              const p = parts as Record<string, unknown>;
              // Own-property reads ONLY: an inherited `time`/`album`/`exif`
              // (prototype member) never existed on the wire and must not
              // count. An own function/symbol value JSON-drops like a missing
              // field instead of rejecting.
              const ownPart = (part: 'time' | 'album' | 'exif'): unknown => {
                if (!Object.hasOwn(p, part)) return undefined;
                const value = p[part];
                return typeof value === 'function' || typeof value === 'symbol' ? undefined : value;
              };
              // Read each part ONCE into locals and validate + store those
              // same values: calling `ownPart` again for the construction
              // would re-read each getter and could store a different value
              // than the one validation approved.
              const timeValue = ownPart('time');
              const albumValue = ownPart('album');
              const exifValue = ownPart('exif');
              const partValues = { time: timeValue, album: albumValue, exif: exifValue };
              for (const partValue of Object.values(partValues)) {
                if (partValue !== undefined && typeof partValue !== 'boolean') {
                  throw new Error('Invalid settings: photoCaptionByMonitor values need boolean time/album/exif');
                }
              }
              normalizedParts = { time: timeValue === true, album: albumValue === true, exif: exifValue === true };
            }
            // Map#set on the TRIMMED key: a later duplicate spelling
            // overwrites the value but keeps the first position.
            normalizedByKey.set(trimmedKey, normalizedParts); // first-wins (dupes skipped above)
          }
          const normalized: Record<string, { time: boolean; album: boolean; exif: boolean }> = {};
          for (const [trimmedKey, normalizedParts] of normalizedByKey) {
            // defineProperty, not assignment: a `__proto__` monitor id must land as an
            // OWN entry, not mutate the normalized object's prototype and vanish.
            Object.defineProperty(normalized, trimmedKey, {
              value: normalizedParts,
              enumerable: true, writable: true, configurable: true,
            });
          }
          (merged as unknown as Record<string, unknown>)[key] = normalized;
          continue;
        } else if (typeof value !== typeof current) {
          throw new Error(`Invalid settings: ${key} must be a ${typeof current}`);
        } else if (typeof value === 'number' && !Number.isFinite(value)) {
          throw new Error(`Invalid settings: ${key} must be finite`);
        } else if (integerKeys.has(key) && typeof value === 'number'
          && (!Number.isInteger(value) || value < 0
            // Serde bounds (reject, never clamp): u64 fields overflow at 2^64,
            // `photoDownloadsPerDay` is u32 and overflows above 2^32-1.
            || (key === 'photoDownloadsPerDay' ? value > 0xffff_ffff : value >= 2 ** 64))) {
          throw new Error(`Invalid settings: ${key} must be a non-negative integer`);
        }
        (merged as unknown as Record<string, unknown>)[key] = value;
      }
      if ([...String(merged.nextHotkey)].length > 64 || [...String(merged.pauseHotkey)].length > 64) {
        throw new Error('Shortcut is too long (64 characters maximum)');
      }
      const hotkeysChanged = merged.nextHotkey !== settings.nextHotkey || merged.pauseHotkey !== settings.pauseHotkey;
      // During the updater install window Rust skips hotkey REGISTRATION entirely
      // (it was just unregistered on purpose): duplicate/invalid-accelerator
      // validation is part of registration, so it is skipped too and the sanitized
      // settings persist as-is. (The >64 length rejection above stays unconditional,
      // mirroring `settings_update`.)
      if (hotkeysChanged && !updaterShutdownRequested) {
        // Duplicate detection on the parsed shortcut, not the raw string: aliases
        // (`Control`/`Ctrl`, `CmdOrCtrl` on this mac-shaped mock), modifier order and
        // key case all denote the same accelerator.
        const next = canonicalAccelerator(String(merged.nextHotkey));
        const pause = canonicalAccelerator(String(merged.pauseHotkey));
        if (next !== null && next === pause) throw new Error('Next and Pause cannot use the same shortcut');
      }
      const spanSourceBefore = spanSourceMonitor()?.monitorId ?? null;
      settings = sanitizeMockSettings(merged);
      // Un-span / span-source change (Rust `set_span_source`): drain the
      // clobbered-source stash so a routed apply's overwrite of the old
      // source entry restores its previous fields (the target entry keeps
      // the applied source it recorded at apply time).
      if ((spanSourceMonitor()?.monitorId ?? null) !== spanSourceBefore) drainClobberedSpanSources();
      emitEvent('settings://changed', structuredClone(settings));
      // Switching TO span (Rust render loop): every already-installed
      // Web/Video/Application runtime now needs its once-per-generation
      // span-unsupported notice.
      if (spanSourceBefore === null && spanSourceMonitor()) emitSpanUnsupportedForInstalledPinned();
      return null;
    },
    update_feed_status: () => 'ok',
    runtime_shutdown_for_update: () => {
      updaterShutdownRequested = true;
      // Abort everything in flight, mirroring the backend's
      // `abort_all_and_wait`: cancel active downloads (their scheduled steps
      // then no-op instead of emitting progress or adding the wallpaper) and
      // settle pending QR/credentials logins as cancelled (their scheduled
      // QR/2FA/finish steps check the flag/generation at execution). Each
      // download emits its terminal progress first: `error` for a
      // Steam-source abort, `cancelled` otherwise.
      cancelActiveDownloads(true);
      settlePendingSteamLogins();
      return null;
    },
    restart_app_after_update: () => {
      updaterShutdownRequested = true;
      cancelActiveDownloads(true);
      settlePendingSteamLogins();
      return null;
    },
    runtime_get_memory_usage: () => ({ residentBytes: 164 * MB }),
    tray_is_reopenable: () => true,
    application_is_trusted: (args) => {
      if (typeof args.wallpaperId !== 'string') throw new Error('Invalid wallpaper id');
      // Rust trim (NEL trims, FEFF doesn't), not JS trim — blank-check, then
      // trim-resolve the lookup to the stored row.
      const rawId = args.wallpaperId;
      if (!rustTrim(rawId)) throw new Error('Invalid wallpaper id');
      // Backend `application_trust_current_for_db`: recompute the current
      // fingerprint and compare with the stored one — an unknown, non-
      // Application, or since-changed executable reads false, never an
      // error and never a stale bare-boolean trust.
      const wallpaper = resolveWallpaperByTrimmedId(rawId);
      if (!wallpaper || wallpaper.type !== 'application') return false;
      // Backend parity: the trust lookup keys on the VERBATIM caller
      // spelling (`application_trust_key(&wallpaper_id)`), not the
      // trim-resolved canonical row id — a padded read misses a trust
      // recorded under the canonical spelling and vice versa.
      return trustedApplications.get(rawId) === fullMockFingerprint(wallpaper);
    },
    application_fingerprint: (args) => {
      if (typeof args.wallpaperId !== 'string') throw new Error('Invalid wallpaper id');
      // An explicitly blank id is invalid; otherwise the Rust library/type gate
      // applies (scene and unknown wallpapers error instead of fingerprinting).
      // Blank-check by Rust trim, lookup trim-resolves to the stored row.
      if (!rustTrim(args.wallpaperId)) {
        throw new Error('Invalid wallpaper id');
      }
      const rawId = args.wallpaperId;
      const wallpaper = applicationWallpaperFor(rawId);
      // FULL fingerprint, mirroring the backend: canonical exe path + companion
      // segment + exe sha256 segment — never the bare exe hex alone, so consent
      // binds to the path and companions the user reviewed.
      return fullMockFingerprint(wallpaper);
    },
    application_set_trusted: (args) => {
      // Serde parity: `wallpaper_id: String` — a missing/non-string id rejects
      // instead of String()-coercing (one-element arrays must not slip through).
      if (typeof args.wallpaperId !== 'string') throw new Error('Invalid wallpaper id');
      // Blank-check by Rust trim, lookup trim-resolves to the stored row.
      const rawId = args.wallpaperId;
      if (!rustTrim(rawId)) throw new Error('Invalid wallpaper id');
      // Trust is recorded only bound to the reviewed fingerprint (backend verifies
      // atomically), and the expectation is required: a missing or blank one fails
      // closed exactly like a mismatched one, never silently trusted.
      // Rust `trim()` (Unicode White_Space: U+0085 trims, U+FEFF does not),
      // not JS trim — a NEL-padded reviewed fingerprint must match, a
      // FEFF-padded one must not.
      const expected = typeof args.expectedFingerprint === 'string' ? rustTrim(args.expectedFingerprint) : '';
      if (!expected) throw new Error('Missing expected executable fingerprint');
      // Same exe lookup as the fingerprint command, after the blank checks.
      const wallpaper = applicationWallpaperFor(rawId);
      // Backend parity (aligned commands): only the FULL current fingerprint
      // (path + companions segment + exe sha256) is accepted — a bare exe hex or
      // a path-less/`lib:`-less form is a changed-since-reviewed rejection,
      // as is any forged companion segment entry.
      const fullForm = fullMockFingerprint(wallpaper);
      if (expected !== fullForm) {
        throw new Error('The Application executable changed since it was reviewed; refusing to trust it');
      }
      // Store under the VERBATIM caller spelling (`rawId`, exactly as
      // passed), mirroring the backend's `application_trust_key` — NOT
      // the resolved canonical row id: a padded set-trusted reads back
      // trusted only under that same padded spelling.
      trustedApplications.set(rawId, fullForm);
      return null;
    },
  };

  // --- Favorites, playlist delete, backup & restore, offline retry (browser-preview behaviour) ---
  const extraHandlers: Record<ExtraCommand, (args: Args) => unknown> = {
    library_set_favorite: (args) => {
      // Serde parity: `favorite: bool` — a missing/wrong-typed value rejects the
      // whole command before the lookup (no Boolean() coercion to false).
      if (typeof args.favorite !== 'boolean') throw new Error('library_set_favorite: favorite must be a boolean');
      // Serde parity: `wallpaper_id: String` is required — a missing/non-string id
      // rejects instead of silently matching nothing (unfavorite no-op included).
      if (typeof args.wallpaperId !== 'string') throw new Error('library_set_favorite: wallpaperId must be a string');
      // Backend db::set_wallpaper_favorite: unfavoriting an unknown id deletes zero
      // rows and succeeds; favoriting one requires the wallpaper to exist.
      // Both directions trim-resolve: a padded favorite id marks the stored
      // row, and a padded unfavorite id CLEARS it (never a silent no-op
      // miss that leaves the star set).
      const favorite = args.favorite;
      const w = resolveWallpaperByTrimmedId(args.wallpaperId);
      if (!w) {
        if (favorite) throw new Error(`Wallpaper '${String(args.wallpaperId)}' is not in the library`);
        return null;
      }
      wallpapers = wallpapers.map((x) => (x === w ? { ...x, isFavorite: favorite } : x));
      return null;
    },
    playlist_delete: (args) => {
      // Serde parity: `playlist_id: String` is required — a missing/non-string id
      // rejects instead of silently matching nothing. Deserialization precedes the
      // updater gate, like every other command's argument checks.
      if (typeof args.playlistId !== 'string') throw new Error('playlist_delete: playlistId must be a string');
      ensureNotUpdaterShutdown();
      // Canonical-equivalent resolution (Rust db::delete_playlist): trim the
      // input id and match trimmed stored spellings in the row, the monitor
      // sources, and positions — a padded delete id resolves the playlist.
      const trimmedDeleteId = rustTrim(args.playlistId);
      const deleteIdMatches = (storedId: string): boolean => rustTrim(storedId) === trimmedDeleteId;
      // Backend db::delete_playlist: deleting an unknown id is a success no-op
      // (zero rows), except displays still sourced to that id fall back to Photos.
      // Capture each affected display's pre-delete state first: Rust's
      // `apply_source(PhotoApi)` -> `show_photo` rollback transiently restores
      // the previous source when no replacement photo can be drawn AND the
      // display was showing a Workshop item (a non-Photo runtime), but
      // `playlist_delete` then re-persists the safe PhotoApi fallback (the
      // deleted playlist must not stay persisted) and surfaces
      // `Playlist deleted, but a display could not switch to photos: …`
      // (the playlist ROW stays deleted; the monitor source ends PhotoApi).
      const affectedMonitors = monitors
        .filter((m) => m.activeSource.kind === 'playlist' && deleteIdMatches(m.activeSource.playlistId));
      const affectedMonitorIds = affectedMonitors.map((m) => m.monitorId);
      const wasShowingWorkshop = new Map(affectedMonitors.map((m) => [m.monitorId, m.activeWallpaperId !== null]));
      // Pinned-draw refusals captured BEFORE the PhotoApi rewrite below:
      // the rewrite to photo_api/null would destroy the pinned evidence
      // `rotate`'s guard keys on, letting the fallback draw land on (and
      // clobber) the span source. Only displays that own their drawn
      // entry are checked (span-shadowed secondaries never draw here).
      const pinnedRefusalsByMonitor = new Map<string, string>();
      for (const monitorId of affectedMonitorIds) {
        if (routedDrawId(monitorId) !== monitorId) continue;
        const refusal = pinnedDrawRefusal(monitorId, routedApplyId(monitorId, true));
        if (refusal) pinnedRefusalsByMonitor.set(monitorId, refusal);
      }
      playlists = playlists.filter((p) => !deleteIdMatches(p.playlistId));
      // Displays that played it go back to photos — applied for real like the
      // backend (`apply_source` -> `show_photo`): draw + emit, not just a rewrite.
      monitors = monitors.map((m) => m.activeSource.kind === 'playlist' && deleteIdMatches(m.activeSource.playlistId)
        ? { ...m, activeSource: { kind: 'photo_api' }, activeWallpaperId: null } : m);
      let firstError: string | null = null;
      for (const monitorId of affectedMonitorIds) {
        // Span-shadowed secondaries are DB-rewrite-only (Rust
        // `playlist_delete`): their persisted source was rewritten to PhotoApi
        // above, but what they DRAW is the span source's entry — a live apply
        // here would route onto that entry, overwrite the spanned wallpaper,
        // and emit a change for a display that did not change. The span
        // source's own visit owns the drawn entry. `routedDrawId` is the
        // mock's installed-attribution routing (`routed_entry_id`).
        // Pinned refusal FIRST (captured pre-rewrite, drawn-entry owners
        // only): after the rewrite the pinned display no longer reads as
        // pinned, so the routed-draw skip below would silently swallow
        // the refusal instead of surfacing it. No draw, no emit — the
        // PhotoApi rewrite above stands as the persisted fallback.
        const pinnedRefusal = pinnedRefusalsByMonitor.get(monitorId);
        if (pinnedRefusal) {
          if (!firstError) {
            firstError = `a display could not switch to photos: ${pinnedRefusal}`;
          }
          continue;
        }
        if (routedDrawId(monitorId) !== monitorId) continue;
        const current = currentPhotoForMonitor(monitorId);
        if (photoMatchesMonitorOrientation(current, monitorId)) {
          drawPhotoForMonitor(monitorId);
          continue;
        }
        try {
          rotate(monitorId, true);
        } catch (error) {
          if (wasShowingWorkshop.get(monitorId)) {
            // No replacement and the deleted playlist was showing a
            // Workshop item: the fallback failed, but Rust does NOT leave
            // the restored previous (`Playlist{deleted}`) source persisted —
            // `playlist_delete` re-persists the safe PhotoApi fallback after
            // a failed `show_photo` rollback resurrects it (playlist.rs), so
            // no later restore/playback chases a deleted playlist forever.
            // Mirror that on the mock entry (the mock's single per-monitor
            // entry is both the persisted source and the drawn entry):
            // keep/persist PhotoApi + no wallpaper, and record the refresh
            // failure instead of swallowing it into a success.
            monitors = monitors.map((m) => (m.monitorId === monitorId
              ? { ...m, activeSource: { kind: 'photo_api' } as WallpaperSource, activeWallpaperId: null }
              : m));
            if (!firstError) {
              firstError = `a display could not switch to photos: ${error instanceof Error ? error.message : String(error)}`;
            }
            continue;
          }
          // Photo/empty runtime: Rust falls back to the current photo (any
          // orientation) or an empty Photo runtime and succeeds — emit
          // that change like `drawPhotoForMonitor`'s failure path does.
          const source = monitors.find((m) => m.monitorId === monitorId)?.activeSource ?? ({ kind: 'photo_api' } as WallpaperSource);
          if (current) clearEmptyPhotoRuntime(monitorId);
          else markEmptyPhotoRuntime(monitorId);
          emitEvent('wallpaper://changed', { monitorId, source: safeClone(source), currentItem: safeClone(current), transitionUsed: settings.transitionType });
          // Loaded only when a photo presents; an empty Photo{None}
          // fallback is changed-only.
          if (current) emitLoadedForPresenting(monitorId, null);
        }
      }
      if (firstError) throw new Error(`Playlist deleted, but ${firstError}`);
      return null;
    },
    backup_export: (args): BackupImportSummary => {
      if (typeof args.path !== 'string') throw new Error('backup_export: path must be a string');
      if (!rustTrim(args.path)) throw new Error('Choose a file for the backup');
      // Backend `backup_export` returns the summary of what was written:
      // settings included, no hotkeys skipped, and the playlist / wallpaper-
      // favorite / library counts from the exported backup.
      return {
        settings: true,
        hotkeysSkipped: false,
        autostartSkipped: false,
        refreshFailures: [],
        playlists: playlists.length,
        favorites: wallpapers.filter((w) => w.isFavorite).length,
        wallpapers: wallpapers.length,
        missingWorkshopIds: [],
      };
    },
    backup_import: (args): BackupImportSummary => {
      if (typeof args.path !== 'string') throw new Error('backup_import: path must be a string');
      // The backend has NO blank-path check on import: opening a blank path
      // fails as a read error (`Could not read {path}: {io error}`).
      if (!rustTrim(args.path)) throw new Error(`Could not read ${args.path}: No such file or directory (os error 2)`);
      return {
        settings: true,
        hotkeysSkipped: false,
        autostartSkipped: false,
        refreshFailures: [],
        playlists: playlists.length,
        // Rust counts only successfully starred WALLPAPER ids from the
        // backup's `favorites` — photo favorites are a separate restore
        // pass that never adds to this summary count.
        favorites: wallpapers.filter((w) => w.isFavorite).length,
        wallpapers: wallpapers.length,
        missingWorkshopIds: args.path.includes('complete') ? [] : ['3800000001', '3800000002'],
      };
    },
    photo_retry_now: () => scheduleActiveFilterRefill(),
  };

  const handlePlugin = (cmd: string, args: Args): unknown => {
    switch (cmd) {
      case 'plugin:app|version':
        return '1.0.0';
      case 'plugin:app|name':
        return 'TruongPaper';
      case 'plugin:updater|check':
        return null; // No update available in browser preview
      case 'plugin:shell|open': {
        // Serde parity for the plugin command: `path: String` is required
        // (no coercion), the optional `with` program deserializes through
        // the plugin's fixed program list (unknown names reject), and the
        // path must match the shell-open scope regex configured in
        // tauri.conf.json `plugins.shell.open` (mirrored verbatim here —
        // the conf file is read-only reference, not imported).
        const shellPath: unknown = args.path;
        if (typeof shellPath !== 'string') throw new Error('plugin:shell|open: path must be a string');
        let withProgram: unknown;
        try {
          withProgram = args.with !== undefined ? args.with : (args as { openWith?: unknown }).openWith;
        } catch { throw new Error('plugin:shell|open: path must be a string'); }
        if (withProgram !== undefined && withProgram !== null) {
          if (typeof withProgram !== 'string') {
            throw new Error(`unknown program (${typeof withProgram})`);
          }
          const knownPrograms = new Set([
            'open', 'start', 'xdg-open', 'gio', 'gnome-open', 'kde-open', 'wslview',
            'firefox', 'chrome', 'google chrome', 'chromium', 'safari',
          ]);
          if (!knownPrograms.has(withProgram.toLowerCase())) {
            throw new Error(`unknown program ${withProgram}`);
          }
        }
        const shellOpenScope = /^(?:[Hh][Tt][Tt][Pp][Ss]?:\/\/[^\s]+|[Ww][Ww][Ww]\.[^\s]+|[Mm][Aa][Ii][Ll][Tt][Oo]:[^@\s,;?%\/\\#]+@[^@\s,;?%\/\\#]+|[Ss][Tt][Ee][Aa][Mm]:\/\/[Uu][Rr][Ll]\/[Cc][Oo][Mm][Mm][Uu][Nn][Ii][Tt][Yy][Ff][Ii][Ll][Ee][Pp][Aa][Gg][Ee]\/[0-9]+)$/;
        if (!shellOpenScope.test(shellPath)) {
          throw new Error(`Scoped command argument at position 0 was found, but failed regex validation ${shellOpenScope.source}`);
        }
        if (typeof window !== 'undefined') window.open(shellPath, '_blank', 'noopener');
        return null;
      }
      case 'plugin:dialog|open':
      case 'plugin:dialog|save': {
        // Only the backup dialogs return a path in the preview; imports and the rest cancel.
        const filters = (args.options as { filters?: Array<{ name?: string }> } | undefined)?.filters;
        return filters?.[0]?.name === 'TruongPaper backup' ? '/mock/truongpaper-backup.json' : null;
      }
      case 'plugin:window|get_all_windows':
        return ['main', 'tray-popover'];
      case 'plugin:webview|get_all_webviews':
        return [
          { windowLabel: 'main', label: 'main' },
          { windowLabel: 'tray-popover', label: 'tray-popover' },
        ];
      case 'plugin:autostart|is_enabled':
        return settings.launchAtLogin;
      default:
        // Window/webview/process plugin calls (hide, minimize, setFocus, …) are no-ops in the browser.
        return null;
    }
  };

  return {
    handle: (cmd, args = {}) => {
      // Top-level own-only snapshot, like the JSON wire: prototype-inherited
      // properties of the caller's args object are dropped (spread copies
      // own enumerable keys only), and each own getter reads once here
      // instead of per handler read. A non-object args passes through.
      const ownArgs: Args = args && typeof args === 'object' ? { ...args } : args;
      if (cmd.startsWith('plugin:')) return handlePlugin(cmd, ownArgs);
      // Own-only dispatch: prototype members (`constructor`, `toString`, …) are
      // not commands and must fall through to the unhandled error.
      const ownHandler = (table: Record<string, (a: Args) => unknown>) =>
        (Object.hasOwn(table, cmd) ? table[cmd] : undefined);
      const handler = ownHandler(handlers as Record<string, (a: Args) => unknown>)
        ?? ownHandler(extraHandlers as Record<string, (a: Args) => unknown>);
      if (!handler) throw new Error(`[mockTauri] Unhandled command: ${cmd}`);
      return handler(ownArgs);
    },
    // Deep-cloned: test/diagnostic callers must never alias (and mutate)
    // the mock's stored savedAlbums/monitors/settings rows through state().
    state: () => ({ photoStatus: photoStatus(), savedAlbums: safeClone(savedAlbums), wallpapers: wallpapersForRead(), monitors: safeClone(monitors), playlists: playlistsForRead(), settings: safeClone(settings) }),
  };
}

/** Invoke functions whose version probe ASYNC-rejected or timed out: a
 *  known-dead invoke must never be probed (and provisionally trusted)
 *  again — the reinstall it triggers (and any later installer call) reads
 *  it as missing without calling it, so a dead singleton cannot loop. */
const deadInvokeFunctions = new WeakSet<object>();
/** Monotonic install generation: bumped at ENTRY of every synchronous
 *  install attempt, so an async probe settling later can tell whether a
 *  NEWER installer call has landed since it started (its capture equals
 *  the counter only when no newer attempt entered). */
let browserPreviewInstallGeneration = 0;
/** How long the invoke version probe may take to settle before it counts
 *  as missing (a never-settling thenable is as inert as a rejecting one). */
const INVOKE_PROBE_TIMEOUT_MS = 500;
interface InvokeProbeState { promise: Promise<void> | null }

/** Install/repair the browser-preview mocks when needed. The install
 *  itself runs synchronously (live-singleton repairs and the wholesale
 *  reinstall land before this returns, exactly as before); the returned
 *  promise additionally settles once the invoke version probe settles:
 *  a probe that resolves leaves the provisional verdict standing, while
 *  an async rejection or a timeout marks that invoke dead and forces
 *  the reinstall before the promise resolves. The promise never
 *  rejects. Callers that do not await it keep the synchronous behavior. */
export function installBrowserPreviewMocksIfNeeded(currentLabel: string = 'main'): Promise<void> {
  const invokeProbeState: InvokeProbeState = { promise: null };
  installBrowserPreviewMocksSync(currentLabel, invokeProbeState);
  return invokeProbeState.promise ?? Promise.resolve();
}

function installBrowserPreviewMocksSync(currentLabel: string, invokeProbeState: InvokeProbeState): void {
  if (typeof window === 'undefined') {
    return;
  }
  // Entry bump: any async probe started by THIS attempt captures the
  // post-bump value, so a later probe settle sees a mismatch only when a
  // newer attempt entered after it.
  browserPreviewInstallGeneration += 1;
  // Already live (the real Tauri shell, or this singleton already
  // installed): internals present WITH a callable invoke. Internals
  // present but invoke MISSING (post-`clearMocks`, which deletes the
  // invoke field but leaves the internals object) must fall through and
  // reinstall a fresh singleton instead of leaving invoke unusable.
  let invokePresent = false;
  let installedWindowLabel: string | null = null;
  let windowsPresent = false;
  let convertPresent = false;
  let callbacksPresent = false;
  let eventUnregisterPresent = false;
  let eventUnregisterFn: unknown;
  /** The `unregisterListener` identity the live return must match: the
   *  first-captured function, or the cheap repair's function when the
   *  repair below installed (and read-back-verified) one. */
  let expectedEventUnregisterFn: unknown;
  // First-capture identities for the live-return re-verification below:
  // the holder and each probed field function are captured ONCE here, and
  // the live return re-reads the window holder and compares — a
  // per-read-changing getter (fresh holder/fields per read) must escalate
  // to the wholesale reinstall instead of trusting this first capture.
  let capturedInternalsHolder: unknown;
  let capturedInvokeFn: unknown;
  let capturedTransformFn: unknown;
  let capturedRunFn: unknown;
  let capturedUnregisterCallbackFn: unknown;
  let capturedCallbacksField: unknown;
  try {
    const internals = (window as unknown as { __TAURI_INTERNALS__?: { invoke?: unknown; convertFileSrc?: unknown; metadata?: unknown } })
      .__TAURI_INTERNALS__;
    capturedInternalsHolder = internals;
    // Behavioral invoke probe: a merely-callable `invoke` can still be
    // inert (a sync noop returning `undefined`, or a throwing stub) —
    // typeof alone would keep that dead singleton live. Probe with the
    // read-only app-version command and require a THENABLE result (the
    // real invoke and the mock IPC wrapper both return promises); a
    // sync throw, a non-thenable return, or a throwing `.then` read all
    // read as missing and force the fresh reinstall. A thenable counts
    // present only PROVISIONALLY: the installer awaits its settlement
    // (see the exported wrapper) — an async REJECTION or a timeout
    // counts as missing too, marking that invoke dead and forcing the
    // reinstall before the returned promise resolves, so a dead
    // singleton kept by a merely-thenable probe cannot stay live. The
    // probe promise's rejection is handled here (never unhandled).
    invokePresent = false;
    try {
      const invokeFn: unknown = internals?.invoke;
      capturedInvokeFn = invokeFn;
      let invokeFnDead = false;
      try {
        invokeFnDead = !!invokeFn
          && (typeof invokeFn === 'object' || typeof invokeFn === 'function')
          && deadInvokeFunctions.has(invokeFn as object);
      } catch { invokeFnDead = false; }
      if (typeof invokeFn === 'function' && !invokeFnDead) {
        const probeResult: unknown = (invokeFn as (cmd: string) => unknown)('plugin:app|version');
        const isThenable = !!probeResult
          && (typeof probeResult === 'object' || typeof probeResult === 'function')
          && typeof (probeResult as { then?: unknown }).then === 'function';
        if (isThenable) {
          invokePresent = true;
          try {
            let probeDone = false;
            let timeoutId: ReturnType<typeof setTimeout> | undefined;
            let resolveProbe: () => void = () => {};
            const probePromise = new Promise<void>((resolve) => { resolveProbe = resolve; });
            invokeProbeState.promise = probePromise;
            // Label capture at probe start: the async reinstall below must
            // abort if the window's label has since changed (a newer
            // installer call for the other window landed meanwhile) —
            // reinstalling under this stale label would revert it.
            const probeStartLabel = currentLabel;
            const probeStartGeneration = browserPreviewInstallGeneration;
            const settleProbe = (failed: boolean): void => {
              if (probeDone) return;
              probeDone = true;
              try { if (timeoutId !== undefined) clearTimeout(timeoutId); } catch { /* timer already gone */ }
              if (failed) {
                try { deadInvokeFunctions.add(invokeFn as object); } catch { /* identity tracking is best-effort */ }
                let stillLive = false;
                try {
                  const liveInternals: unknown = (window as unknown as { __TAURI_INTERNALS__?: { invoke?: unknown } }).__TAURI_INTERNALS__;
                  stillLive = (liveInternals as { invoke?: unknown } | undefined)?.invoke === invokeFn;
                } catch { stillLive = false; }
                if (stillLive) {
                  // Abort the reinstall when the label changed since the
                  // probe started: compare the live metadata label
                  // against the captured probe-start label.
                  let liveLabel: string | null = null;
                  try {
                    const liveInternals2: unknown = (window as unknown as { __TAURI_INTERNALS__?: { metadata?: { currentWindow?: { label?: unknown }; currentWebview?: { label?: unknown; windowLabel?: unknown } } } }).__TAURI_INTERNALS__;
                    const metadata: unknown = (liveInternals2 as { metadata?: unknown } | undefined)?.metadata;
                    const labelValue: unknown = (metadata as { currentWindow?: { label?: unknown } } | undefined)?.currentWindow?.label
                      ?? (metadata as { currentWebview?: { label?: unknown } } | undefined)?.currentWebview?.label
                      ?? (metadata as { currentWebview?: { windowLabel?: unknown } } | undefined)?.currentWebview?.windowLabel;
                    // An empty-string label is UNREADABLE, exactly like a
                    // missing/non-string one (`''` = null parity): it must
                    // take the null reinstall leg below, not abort it as a
                    // "different window" label.
                    liveLabel = typeof labelValue === 'string' && labelValue.length > 0 ? labelValue : null;
                  } catch { liveLabel = null; }
                  // Reinstall on a dead invoke even when the live label is
                  // UNREADABLE (`null`: missing/throwing/non-string metadata)
                  // — but only when NO newer install generation landed
                  // since this probe started (a newer attempt bumps the
                  // counter at entry and owns the verdict now; reinstalling
                  // over it would clobber its install). A different
                  // non-null live label still aborts (newer window won).
                  const newerInstallLanded = browserPreviewInstallGeneration !== probeStartGeneration;
                  if (!newerInstallLanded && (liveLabel === probeStartLabel || liveLabel === null)) {
                    try { installBrowserPreviewMocksSync(currentLabel, { promise: null }); } catch { /* the fresh install is best-effort */ }
                  }
                }
              }
              resolveProbe();
            };
            try { timeoutId = setTimeout(() => { settleProbe(true); }, INVOKE_PROBE_TIMEOUT_MS); } catch { timeoutId = undefined; }
            try {
              void Promise.resolve(probeResult as PromiseLike<unknown>).then(
                // The probe command is `plugin:app|version`, for which the
                // real shell and this mock both resolve a non-empty string
                // ('1.0.0'): a resolution that is undefined/empty/non-string
                // is a dead invoke exactly like a rejection, not a pass.
                (probeValue: unknown) => { settleProbe(!(typeof probeValue === 'string' && probeValue.length > 0)); },
                () => { settleProbe(true); },
              );
            } catch { settleProbe(true); }
          } catch { invokePresent = false; }
        }
      }
    } catch { invokePresent = false; }
    // Event-plugin internals (separate window field): `listen()`'s
    // unlisten path calls `__TAURI_EVENT_PLUGIN_INTERNALS__.unregisterListener`
    // directly, so a deleted/non-function field there is a partial install
    // the repair path below restores (guarded read: a throwing accessor
    // reads as missing).
    try {
      const eventInternals: unknown = (window as unknown as { __TAURI_EVENT_PLUGIN_INTERNALS__?: { unregisterListener?: unknown } })
        .__TAURI_EVENT_PLUGIN_INTERNALS__;
      eventUnregisterFn = eventInternals
        ? (eventInternals as { unregisterListener?: unknown }).unregisterListener
        : undefined;
      eventUnregisterPresent = typeof eventUnregisterFn === 'function';
    } catch { eventUnregisterPresent = false; eventUnregisterFn = undefined; }
    expectedEventUnregisterFn = eventUnregisterFn;
    if (internals && typeof internals === 'object') {
      // Behavioral convertFileSrc probe: a callable-but-inert field (sync
      // noop, identity pass-through, throwing stub) still passes a typeof
      // check while every asset URL stays broken. Require the converted
      // form of a probe path: a string different from the input that
      // contains the URI-encoded path (the real shell's asset protocol
      // and this mock's `macos` form both satisfy this on every OS).
      try {
        const convertFn: unknown = internals.convertFileSrc;
        if (typeof convertFn === 'function') {
          const probePath = '/mock-probe.jpg';
          const converted: unknown = (convertFn as (path: string) => unknown)(probePath);
          convertPresent = typeof converted === 'string'
            && converted !== probePath
            && converted.includes(encodeURIComponent(probePath));
        } else {
          convertPresent = false;
        }
      } catch { convertPresent = false; }
      // Callback-field partial install: a live invoke whose
      // transformCallback/runCallback/callbacks/unregisterCallback field
      // was deleted (or replaced with a non-usable value) cannot deliver
      // events — dispatch and `listen()` both go through those fields.
      // Each field is read under its own guard (a throwing getter reads
      // as missing) and ANY missing field forces the full reinstall
      // below instead of the live-singleton return.
      try {
        const callbackInternals = internals as unknown as Record<string, unknown>;
        const readField = (key: string): unknown => {
          try { return callbackInternals[key]; } catch { return undefined; }
        };
        const callbacksField = readField('callbacks');
        const transformField = readField('transformCallback');
        const runField = readField('runCallback');
        const unregisterField = readField('unregisterCallback');
        capturedCallbacksField = callbacksField;
        capturedTransformFn = transformField;
        capturedRunFn = runField;
        capturedUnregisterCallbackFn = unregisterField;
        callbacksPresent = typeof transformField === 'function'
          && typeof runField === 'function'
          && typeof unregisterField === 'function'
          && callbacksField instanceof Map;
        // Inert-field probe: a noop `transformCallback`/`runCallback` is
        // still `typeof 'function'`, so the presence check alone passes
        // it while event delivery through it is dead. Treat inert fields
        // as missing (force the fresh reinstall): register a probe
        // callback through the live fields and require `runCallback` to
        // actually invoke it, then unregister the probe. Any throw or
        // non-delivery reads as inert. The registry must be a real `Map`
        // (an array registry passes an object check but holds no
        // callbacks), checked above.
        if (callbacksPresent) {
          try {
            let probeRan = false;
            let probeReceived: unknown;
            const registry = callbacksField as Map<unknown, unknown>;
            let sizeBefore = -1;
            try { sizeBefore = registry.size; } catch { sizeBefore = -1; }
            const probeId: unknown = (transformField as (cb: (data: unknown) => void) => unknown)((data: unknown) => {
              probeRan = true;
              probeReceived = data;
            });
            if (typeof probeId !== 'number') {
              callbacksPresent = false;
            } else {
              // Registration must actually ADD the probe to the exposed
              // registry (a transform/run pair backed by a private store
              // would deliver yet leave the exposed registry dead).
              let sizeAfterRegister = -1;
              try { sizeAfterRegister = registry.size; } catch { sizeAfterRegister = -1; }
              if (sizeBefore < 0 || sizeAfterRegister !== sizeBefore + 1) callbacksPresent = false;
              // Data-delivery probe: the transform output (the registered
              // wrapper) must APPLY the exact probe argument handed to
              // `runCallback` to the probe callback — a pair that merely
              // invokes the callback with no/wrong data is inert for real
              // event delivery (payloads would arrive empty) and must
              // read as missing.
              const probeSentinel = 'truongpaper-mock-probe-data-delivery';
              (runField as (id: number, data: unknown) => unknown)(probeId, probeSentinel);
              try { (unregisterField as (id: number) => unknown)(probeId); } catch { callbacksPresent = false; }
              // Unregistration must actually REMOVE the probe: registry
              // back to its pre-probe size with the id gone. An inert
              // `unregisterCallback` passes typeof yet leaks every id.
              let sizeAfterUnregister = -1;
              let stillRegistered = true;
              try {
                sizeAfterUnregister = registry.size;
                stillRegistered = registry.has(probeId);
              } catch { stillRegistered = true; }
              if (stillRegistered || sizeAfterUnregister !== sizeBefore) callbacksPresent = false;
              if (!probeRan || probeReceived !== probeSentinel) callbacksPresent = false;
            }
          } catch { callbacksPresent = false; }
        }
        // Event-unregister probe (behavioral): a callable-but-inert (or
        // throwing) `unregisterListener` passes typeof while `listen()`'s
        // unlisten path silently keeps the callback registered. Register
        // a probe callback through the live fields, run the event field
        // against it, and require the registry to drop it. Only probed
        // when the callback fields themselves are live (otherwise the
        // reinstall below decides everything anyway); the probe callback
        // is cleaned up best-effort either way.
        if (callbacksPresent && eventUnregisterPresent && typeof eventUnregisterFn === 'function') {
          try {
            const registry = callbacksField as Map<unknown, unknown>;
            let sizeBefore = -1;
            try { sizeBefore = registry.size; } catch { sizeBefore = -1; }
            const probeId: unknown = (transformField as (cb: () => void) => unknown)(() => {});
            if (typeof probeId !== 'number') {
              eventUnregisterPresent = false;
            } else {
              let threw = false;
              try {
                (eventUnregisterFn as (event: string, id: number) => unknown)('mock-probe', probeId);
              } catch { threw = true; }
              let stillRegistered = true;
              let sizeAfter = -1;
              try {
                stillRegistered = registry.has(probeId);
                sizeAfter = registry.size;
              } catch { stillRegistered = true; }
              if (threw || stillRegistered || sizeAfter !== sizeBefore) eventUnregisterPresent = false;
              try {
                if (registry.has(probeId)) (unregisterField as (id: number) => unknown)(probeId);
              } catch { /* probe cleanup is best-effort */ }
            }
          } catch { eventUnregisterPresent = false; }
        }
      } catch { callbacksPresent = false; }
      try {
        const metadata = (internals as {
          metadata?: { currentWindow?: { label?: unknown }; currentWebview?: { label?: unknown; windowLabel?: unknown } };
        }).metadata;
        const windowLabelField: unknown = metadata?.currentWindow?.label;
        const webviewLabelField: unknown = metadata?.currentWebview?.label;
        const webviewWindowLabelField: unknown = metadata?.currentWebview?.windowLabel;
        const label = windowLabelField
          ?? webviewLabelField
          ?? webviewWindowLabelField;
        installedWindowLabel = typeof label === 'string' && label ? label : null;
        // COMPLETE metadata only counts as present: a split object (only
        // `currentWindow`, only `currentWebview`, or a webview carrying
        // `windowLabel` but no `label`) reads a label through one leg yet
        // leaves the other accessor broken (`getCurrentWebview()` throws)
        // — that is a partial install the repair path must restore via
        // `mockWindows`, not a live windows install. BOTH legs must also
        // AGREE: `currentWindow.label`, `currentWebview.label`, and
        // `currentWebview.windowLabel` all equal — a mismatch (window say
        // `main`, webview say `tray-popover`) passes the per-field checks
        // and the first-leg label read above, yet `getCurrentWebview()`
        // would report the wrong window entirely. Mismatch reads as not
        // present and forces the repair below.
        windowsPresent = typeof windowLabelField === 'string' && windowLabelField.length > 0
          && typeof webviewLabelField === 'string' && webviewLabelField.length > 0
          && typeof webviewWindowLabelField === 'string' && webviewWindowLabelField.length > 0
          && windowLabelField === webviewLabelField
          && webviewLabelField === webviewWindowLabelField;
      } catch { installedWindowLabel = null; windowsPresent = false; }
    }
  } catch { invokePresent = false; installedWindowLabel = null; windowsPresent = false; convertPresent = false; callbacksPresent = false; }
  if (invokePresent && callbacksPresent) {
    // Already live with a complete callback registry: never reinstall the
    // IPC singleton (that would reset the backend state, the event bus,
    // and the callback registry under live listeners) — but repair a
    // PARTIAL install (windows/convertible fields only) and honor a label
    // switch. A missing windows metadata or a stale current label gets a
    // fresh `mockWindows(currentLabel, …)`; a missing/non-function
    // `convertFileSrc` gets a fresh `mockConvertFileSrc`. With the real
    // shell present, both are already correct for this window's label,
    // so neither repair fires.
    const otherLabel = currentLabel === 'tray-popover' ? 'main' : 'tray-popover';
    // A repair that cannot land even through its defineProperty fallback
    // (getter-only/non-configurable field on a holder that also refuses
    // redefinition) leaves the live install broken for that surface —
    // escalate to the FULL reinstall below (which wholesale-replaces the
    // window internals objects) instead of returning a knowingly broken
    // live singleton. Successful cheap repairs still return here and the
    // backend singleton (and its mutated state) survives.
    let escalateToReinstall = false;
    const readLiveInternals = (): Record<string, unknown> | null => {
      try {
        const live: unknown = (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
        return live && typeof live === 'object' ? live as Record<string, unknown> : null;
      } catch { return null; }
    };
    const metadataLabelsOk = (): boolean => {
      try {
        const live = readLiveInternals();
        const metadata = live?.metadata as { currentWindow?: { label?: unknown }; currentWebview?: { label?: unknown; windowLabel?: unknown } } | undefined;
        return metadata?.currentWindow?.label === currentLabel
          && metadata?.currentWebview?.label === currentLabel
          && metadata?.currentWebview?.windowLabel === currentLabel;
      } catch { return false; }
    };
    if (!windowsPresent || (installedWindowLabel !== null && installedWindowLabel !== currentLabel)) {
      try { mockWindows(currentLabel, otherLabel); } catch { /* defineProperty fallback below */ }
      if (!metadataLabelsOk()) {
        // `mockWindows` assigns `metadata` onto the live internals holder:
        // a getter-only field makes that assignment throw (or silently
        // no-op), leaving the split/mismatched metadata in place. Swap
        // the descriptor on the holder instead — never a reinstall yet.
        try {
          const live = readLiveInternals();
          if (!live) throw new Error('live internals holder unavailable for metadata repair');
          Object.defineProperty(live, 'metadata', {
            value: {
              currentWindow: { label: currentLabel },
              currentWebview: { windowLabel: currentLabel, label: currentLabel },
            },
            writable: true, configurable: true, enumerable: true,
          });
        } catch { /* escalation decision below */ }
      }
      if (!metadataLabelsOk()) escalateToReinstall = true;
    }
    // Behavioral convert check, shared by the presence verdict and the
    // post-repair verification (same probe path as detection).
    const convertBehaviorOk = (): boolean => {
      try {
        const live = readLiveInternals();
        const convertFn: unknown = live?.convertFileSrc;
        if (typeof convertFn !== 'function') return false;
        const probePath = '/mock-probe.jpg';
        const converted: unknown = (convertFn as (path: string) => unknown)(probePath);
        return typeof converted === 'string'
          && converted !== probePath
          && converted.includes(encodeURIComponent(probePath));
      } catch { return false; }
    };
    if (!convertPresent) {
      try { mockConvertFileSrc('macos'); } catch { /* defineProperty fallback below */ }
      if (!convertBehaviorOk()) {
        // Getter-only `convertFileSrc`: the assignment inside
        // `mockConvertFileSrc` cannot land — redefine the field on the
        // live holder with the same macos-form conversion the mock
        // installs, then verify behaviorally before staying live.
        try {
          const live = readLiveInternals();
          if (!live) throw new Error('live internals holder unavailable for convert repair');
          Object.defineProperty(live, 'convertFileSrc', {
            value: (filePath: string, protocol = 'asset') => `${protocol}://localhost/${encodeURIComponent(filePath)}`,
            writable: true, configurable: true, enumerable: true,
          });
        } catch { /* escalation decision below */ }
      }
      if (!convertBehaviorOk()) escalateToReinstall = true;
    }
    // Event-internals repair (same cheap-repair class): restore a deleted
    // `unregisterListener` on the EXISTING event-internals object (never
    // a reinstall — the backend singleton and its state survive). The
    // restored function unregisters by callback id through the live
    // internals, mirroring the api-mocks implementation. Assignment
    // first, verified by read-back; a getter-only field falls back to a
    // defineProperty on that object; a FROZEN holder (both assignment and
    // holder-level redefinition refuse) or a missing/throwing holder
    // escalates to a WHOLESALE window-level replace of the holder itself
    // — none of these read a throwing getter into an escape.
    if (!eventUnregisterPresent && !escalateToReinstall) {
      try {
        const unregisterListener = (_event: unknown, id: unknown): void => {
          try {
            const liveInternals: unknown = (window as unknown as { __TAURI_INTERNALS__?: { unregisterCallback?: unknown } })
              .__TAURI_INTERNALS__;
            const unregisterCallback: unknown = (liveInternals as { unregisterCallback?: unknown } | undefined)?.unregisterCallback;
            if (typeof unregisterCallback === 'function') (unregisterCallback as (cbId: unknown) => void)(id);
          } catch { /* already gone */ }
        };
        const holderReadsBack = (holder: unknown): boolean => {
          try {
            return !!holder && typeof holder === 'object'
              && (holder as { unregisterListener?: unknown }).unregisterListener === unregisterListener;
          } catch { return false; }
        };
        let repaired = false;
        let holder: unknown;
        try {
          holder = (window as unknown as { __TAURI_EVENT_PLUGIN_INTERNALS__?: unknown }).__TAURI_EVENT_PLUGIN_INTERNALS__;
        } catch { holder = undefined; }
        if (holder && typeof holder === 'object') {
          try {
            (holder as Record<string, unknown>).unregisterListener = unregisterListener;
          } catch {
            try {
              Object.defineProperty(holder, 'unregisterListener', {
                value: unregisterListener, writable: true, configurable: true, enumerable: true,
              });
            } catch { /* frozen holder: wholesale replace below */ }
          }
          repaired = holderReadsBack(holder);
        }
        if (repaired) {
          try {
            const reread: unknown = (window as unknown as { __TAURI_EVENT_PLUGIN_INTERNALS__?: unknown })
              .__TAURI_EVENT_PLUGIN_INTERNALS__;
            repaired = reread === holder && holderReadsBack(reread);
          } catch { repaired = false; }
        }
        if (!repaired) {
          try {
            Object.defineProperty(window, '__TAURI_EVENT_PLUGIN_INTERNALS__', {
              value: { unregisterListener }, writable: true, configurable: true, enumerable: true,
            });
          } catch {
            try {
              (window as unknown as Record<string, unknown>).__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener };
            } catch { /* best effort: the live IPC stays usable */ }
          }
          try {
            repaired = holderReadsBack((window as unknown as { __TAURI_EVENT_PLUGIN_INTERNALS__?: unknown }).__TAURI_EVENT_PLUGIN_INTERNALS__);
          } catch { repaired = false; }
        }
        // A verified repair becomes the identity the live return expects.
        if (repaired) expectedEventUnregisterFn = unregisterListener;
      } catch { /* repair is best-effort; the live IPC stays usable */ }
    }
    if (!escalateToReinstall) {
      // Live-return re-verification: re-read the WINDOW holder and re-probe
      // the fields NOW instead of trusting the first capture above — a
      // per-read-changing getter (fresh holder, invoke, or callback fields
      // per read) must escalate to the wholesale reinstall below. The
      // invoke is compared by identity only (never re-called here: its
      // first probe's async settle owns the verdict, and a dead invoke
      // must be probed exactly once); labels/convert are re-probed
      // behaviorally and the callback pair re-probes exact delivery.
      const liveReturnVerified = ((): boolean => {
        try {
          const live = readLiveInternals();
          if (!live || live !== capturedInternalsHolder) return false;
          const liveInvoke: unknown = live.invoke;
          if (typeof liveInvoke !== 'function' || liveInvoke !== capturedInvokeFn) return false;
          try {
            if (deadInvokeFunctions.has(liveInvoke as object)) return false;
          } catch { /* identity tracking is best-effort */ }
          const liveTransform: unknown = live.transformCallback;
          const liveRun: unknown = live.runCallback;
          const liveUnregisterCallback: unknown = live.unregisterCallback;
          const liveCallbacks: unknown = live.callbacks;
          if (liveTransform !== capturedTransformFn || liveRun !== capturedRunFn
            || liveUnregisterCallback !== capturedUnregisterCallbackFn
            || liveCallbacks !== capturedCallbacksField || !(liveCallbacks instanceof Map)) return false;
          if (!metadataLabelsOk() || !convertBehaviorOk()) return false;
          // Event holder re-read: its identity may legitimately have been
          // replaced by the cheap repair above, but the CURRENT holder's
          // `unregisterListener` must be (a) identity-equal to the
          // first-captured/repaired function (a per-read-changing getter
          // handing back a fresh inert stub per read must escalate, not
          // pass a typeof check), and (b) behaviorally live: probed below
          // against a callback registered through the live registry,
          // exactly like the first-capture probe.
          try {
            const eventHolder: unknown = (window as unknown as { __TAURI_EVENT_PLUGIN_INTERNALS__?: unknown }).__TAURI_EVENT_PLUGIN_INTERNALS__;
            if (!eventHolder || typeof eventHolder !== 'object') return false;
            let liveUnregisterListener: unknown;
            try {
              liveUnregisterListener = (eventHolder as { unregisterListener?: unknown }).unregisterListener;
            } catch { return false; }
            if (typeof liveUnregisterListener !== 'function'
              || expectedEventUnregisterFn === undefined
              || liveUnregisterListener !== expectedEventUnregisterFn) return false;
            const registry = liveCallbacks as Map<unknown, unknown>;
            let sizeBefore = -1;
            try { sizeBefore = registry.size; } catch { return false; }
            if (sizeBefore < 0) return false;
            const probeId: unknown = (liveTransform as (cb: () => void) => unknown)(() => {});
            if (typeof probeId !== 'number') return false;
            let probeThrew = false;
            try {
              (liveUnregisterListener as (event: string, id: number) => unknown)('mock-probe', probeId);
            } catch { probeThrew = true; }
            let stillRegistered = true;
            let sizeAfter = -1;
            try {
              stillRegistered = registry.has(probeId);
              sizeAfter = registry.size;
            } catch { stillRegistered = true; }
            if (probeThrew || stillRegistered || sizeAfter !== sizeBefore) {
              try {
                if (registry.has(probeId)) (liveUnregisterCallback as (id: number) => unknown)(probeId);
              } catch { /* probe cleanup is best-effort */ }
              return false;
            }
          } catch { return false; }
          // Callback delivery re-probe through the live fields.
          try {
            const registry = liveCallbacks as Map<unknown, unknown>;
            let sizeBefore = -1;
            try { sizeBefore = registry.size; } catch { return false; }
            if (sizeBefore < 0) return false;
            let probeRan = false;
            let probeReceived: unknown;
            const probeId: unknown = (liveTransform as (cb: (data: unknown) => void) => unknown)((data: unknown) => {
              probeRan = true;
              probeReceived = data;
            });
            if (typeof probeId !== 'number') return false;
            let sizeAfterRegister = -1;
            try { sizeAfterRegister = registry.size; } catch { /* checked below */ }
            if (sizeAfterRegister !== sizeBefore + 1) {
              try { (liveUnregisterCallback as (id: number) => unknown)(probeId); } catch { /* best effort */ }
              return false;
            }
            const sentinel = 'truongpaper-mock-probe-live-return';
            (liveRun as (id: number, data: unknown) => unknown)(probeId, sentinel);
            let unregisterThrew = false;
            try { (liveUnregisterCallback as (id: number) => unknown)(probeId); } catch { unregisterThrew = true; }
            let stillRegistered = true;
            let sizeAfter = -1;
            try {
              stillRegistered = registry.has(probeId);
              sizeAfter = registry.size;
            } catch { stillRegistered = true; }
            if (unregisterThrew || stillRegistered || sizeAfter !== sizeBefore || !probeRan || probeReceived !== sentinel) return false;
          } catch { return false; }
          return true;
        } catch { return false; }
      })();
      if (liveReturnVerified) return;
      escalateToReinstall = true;
    }
    // Escalated: fall through to the wholesale reinstall below.
  }

  const otherLabel = currentLabel === 'tray-popover' ? 'main' : 'tray-popover';
  // Replace any pre-existing internals object wholesale: a field defined
  // getter-only (hostile/partial tampering) would otherwise make
  // mockWindows/mockIPC throw when assigning onto it, aborting reinstall.
  // Wholesale replace WITHOUT re-reading the prop: the existing
  // `__TAURI_INTERNALS__` may be a window-level accessor whose getter
  // THROWS (hostile/partial tampering) — reading it here (or comparing
  // against a re-read after an assignment attempt) would invoke that
  // getter and abort the reinstall before `mockWindows`/`mockIPC` could
  // replace it. `defineProperty` swaps the descriptor itself (a
  // configurable accessor is replaced without ever invoking its getter);
  // the assignment fallback covers a plain writable data property a
  // defineProperty refusal left intact.
  try {
    Object.defineProperty(window, '__TAURI_INTERNALS__', {
      value: {}, writable: true, configurable: true, enumerable: true,
    });
  } catch {
    try {
      (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
    } catch { /* best effort: the assigns below may still work */ }
  }
  // Same wholesale replace for the EVENT plugin internals: `mockWindows`/
  // `mockIPC` READ `window.__TAURI_EVENT_PLUGIN_INTERNALS__` (and assign
  // `unregisterListener` onto the holder) — a throwing window-level getter
  // or a frozen holder would abort the reinstall exactly like the
  // internals twin above. `defineProperty` swaps the descriptor without
  // invoking any getter and drops any frozen holder for a fresh object,
  // whose `unregisterListener` mockIPC then assigns normally.
  try {
    Object.defineProperty(window, '__TAURI_EVENT_PLUGIN_INTERNALS__', {
      value: {}, writable: true, configurable: true, enumerable: true,
    });
  } catch {
    try {
      (window as unknown as Record<string, unknown>).__TAURI_EVENT_PLUGIN_INTERNALS__ = {};
    } catch { /* best effort: the assigns below may still work */ }
  }
  // Guarded reinstall installs + field-by-field repair fallback: when a
  // WINDOW field is non-configurable, the wholesale replaces above
  // refuse, and `mockWindows`/`mockConvertFileSrc` then throw inside
  // `mockInternals`' window assignment — aborting the whole reinstall.
  // Catch each install and repair the ONE field it owns directly on the
  // EXISTING holder (assignment, then a per-field `defineProperty`, each
  // guarded), so no throw ever escapes the installer and every field
  // that CAN land does land.
  const repairInternalsField = (key: string, value: unknown): void => {
    try {
      const holder: unknown = (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
      if (!holder || typeof holder !== 'object') return;
      try {
        (holder as Record<string, unknown>)[key] = value;
        return;
      } catch { /* fall through to the per-field redefinition */ }
      try {
        Object.defineProperty(holder, key, {
          value, writable: true, configurable: true, enumerable: true,
        });
      } catch { /* non-configurable field: that one field stays broken, the rest land */ }
    } catch { /* holder read guarded: repair is best-effort */ }
  };
  const repairEventField = (key: string, value: unknown): void => {
    try {
      const holder: unknown = (window as unknown as { __TAURI_EVENT_PLUGIN_INTERNALS__?: unknown }).__TAURI_EVENT_PLUGIN_INTERNALS__;
      if (!holder || typeof holder !== 'object') return;
      try {
        (holder as Record<string, unknown>)[key] = value;
        return;
      } catch { /* fall through to the per-field redefinition */ }
      try {
        Object.defineProperty(holder, key, {
          value, writable: true, configurable: true, enumerable: true,
        });
      } catch { /* non-configurable field: that one field stays broken, the rest land */ }
    } catch { /* holder read guarded: repair is best-effort */ }
  };
  try {
    mockWindows(currentLabel, otherLabel);
  } catch {
    repairInternalsField('metadata', {
      currentWindow: { label: currentLabel },
      currentWebview: { windowLabel: currentLabel, label: currentLabel },
    });
  }
  try {
    mockConvertFileSrc('macos');
  } catch {
    repairInternalsField('convertFileSrc', (filePath: string, protocol = 'asset') => `${protocol}://localhost/${encodeURIComponent(filePath)}`);
  }

  // Minimal event bus (instead of mockIPC's `shouldMockEvents`, whose unlisten
  // leaves stale handler ids behind and logs "Couldn't find callback id").
  const eventHandlers = new Map<string, Array<{ id: number; target: unknown }>>();
  /** Guarded `console.error`: a logging failure (or a throwing spy/console)
   *  must never break dispatch isolation below. */
  const safeConsoleError = (...args: unknown[]): void => {
    try { console.error(...args); } catch { /* logging never breaks dispatch */ }
  };
  /** The label an event target names, in any accepted spelling: the
   *  tagged `{kind, label}` form (`label`, then `windowLabel` as a legacy
   *  read fallback) or the seq form `["AnyLabel", "main"]` (second element
   *  is the label); null when the target names no label (`{kind:'Any'}`,
   *  `{kind:'App'}`, `["Any"]`, …). */
  const targetLabelOf = (target: unknown): string | null => {
    try {
      if (typeof target === 'string') return target;
      if (Array.isArray(target)) {
        const label: unknown = target[1];
        return typeof label === 'string' ? label : null;
      }
      if (target && typeof target === 'object') {
        const label: unknown = (target as { label?: unknown }).label;
        if (typeof label === 'string') return label;
        const windowLabel: unknown = (target as { windowLabel?: unknown }).windowLabel;
        if (typeof windowLabel === 'string') return windowLabel;
      }
    } catch { /* hostile target: no label read */ }
    return null;
  };
  /** An `Any` target (the JS API's default listener target, or no target
   *  at all) matches every emit target. The seq spelling `["Any"]` counts
   *  too. */
  const isAnyTarget = (target: unknown): boolean => {
    try {
      if (target === undefined || target === null) return true;
      if (Array.isArray(target)) return target[0] === 'Any';
      if (typeof target === 'object') {
        return (target as { kind?: unknown }).kind === 'Any';
      }
    } catch { return false; }
    return false;
  };
  /** Rust `EventTarget` serde parity for the raw plugin commands: the
   *  real event plugin deserializes `target` as its `EventTarget` enum
   *  (`#[serde(tag = "kind")]`), so ONLY the shapes that enum can
   *  represent deserialize — everything else REJECTS instead of being
   *  silently treated as `Any`:
   *  - tagged unit variants `{kind:'Any'}` / `{kind:'App'}`;
   *  - tagged labelled variants `{kind:'AnyLabel'|'Window'|'Webview'|
   *    'WebviewWindow', label: <string>}` — the `label` field is
   *    REQUIRED (a `Webview` spelled with `id` instead of `label` does
   *    not deserialize);
   *  - seq forms `["Any"]` / `["App"]` and `["AnyLabel"|"Window"|
   *    "Webview"|"WebviewWindow", <string label>]`.
   *  A bare label string, a label-only `{label}` / `{windowLabel}` object,
   *  a missing/null/number/boolean target, `{}`, an unknown `kind`, or a
   *  labelled kind without a string label all reject. (The JS API never
   *  sends those spellings raw: it converts a string target to
   *  `{kind:'AnyLabel', label}` itself.) Every read is guarded: a
   *  throwing getter is simply an invalid target. */
  const isValidEventTarget = (target: unknown): boolean => {
    try {
      if (Array.isArray(target)) {
        let seqKind: unknown;
        let seqLabel: unknown;
        try { seqKind = target[0]; } catch { return false; }
        if (seqKind !== 'Any' && seqKind !== 'App'
          && seqKind !== 'AnyLabel' && seqKind !== 'Window'
          && seqKind !== 'Webview' && seqKind !== 'WebviewWindow') return false;
        if (seqKind === 'Any' || seqKind === 'App') return target.length === 1;
        if (target.length !== 2) return false;
        try { seqLabel = target[1]; } catch { return false; }
        return typeof seqLabel === 'string';
      }
      if (!target || typeof target !== 'object') return false;
      const record = target as Record<string, unknown>;
      let kind: unknown;
      try { kind = record.kind; } catch { return false; }
      if (typeof kind !== 'string') return false;
      if (kind === 'Any' || kind === 'App') return true;
      if (kind === 'AnyLabel' || kind === 'Window' || kind === 'Webview' || kind === 'WebviewWindow') {
        try { return typeof record.label === 'string'; } catch { return false; }
      }
      return false;
    } catch { return false; }
  };
  /** Event-name validation for the raw plugin commands, mirroring the
   *  Rust `EventName` deserializer exactly: every character must be
   *  alphanumeric (Rust `char::is_alphanumeric`, approximated here with
   *  the Unicode Alphabetic/Number categories) or one of `-`/`/`:`/`_`
   *  (the empty name vacuously passes the Rust `all()` check). A
   *  non-string name rejects as a type error; any other character
   *  rejects with the Rust message instead of registering/emitting under
   *  a name no real listener could use. */
  const EVENT_NAME_PATTERN = /^[\p{Alphabetic}\p{N}\-/:_]*$/u;
  const validateEventName = (commandLabel: string, event: unknown): string => {
    if (typeof event !== 'string') throw new Error(`${commandLabel}: event name must be a string`);
    if (!EVENT_NAME_PATTERN.test(event)) throw new Error(`${commandLabel}: Event name must include only alphanumeric characters, -, /, : and _.`);
    return event;
  };
  /** Emit-target matching for `emit_to`: `Any` on either side matches;
   *  otherwise the named labels must be equal (kind spellings —
   *  AnyLabel/Window/Webview — do not matter, the label does); label-less
   *  targets fall back to exact structural equality. */
  const targetsMatch = (listenerTarget: unknown, emitTarget: unknown): boolean => {
    try {
      if (isAnyTarget(emitTarget) || isAnyTarget(listenerTarget)) return true;
      const listenerLabel = targetLabelOf(listenerTarget);
      const emitLabel = targetLabelOf(emitTarget);
      if (listenerLabel !== null && emitLabel !== null) return listenerLabel === emitLabel;
      try { return JSON.stringify(listenerTarget) === JSON.stringify(emitTarget); } catch { return listenerTarget === emitTarget; }
    } catch { return false; }
  };
  const dispatch = (event: string, payload: unknown, emitTarget?: unknown) => {
    // Per-handler isolation: one listener throwing (including a hostile
    // `runCallback`) must not abort delivery to the remaining listeners —
    // and must never reject back into the emitting command (a
    // `settings_update` that already persisted would otherwise reject its
    // invoke because a listener threw on the emit that follows it). The
    // failure is LOGGED (guarded), never swallowed silently: tests and
    // devtools can see which listener failed while the rest still receive
    // the event. The payload is CLONED PER LISTENER: one listener mutating
    // its event object must not leak into another listener's payload (or
    // back into the emitter's object). With no emit target this is a
    // broadcast (backend emits and `plugin:event|emit`) delivered to every
    // listener; `emit_to` passes its target and only matching listeners
    // receive it.
    const targeted = emitTarget !== undefined;
    for (const listener of [...(eventHandlers.get(event) ?? [])]) {
      const id = listener.id;
      if (targeted && !targetsMatch(listener.target, emitTarget)) continue;
      try {
        const internals = (window as unknown as { __TAURI_INTERNALS__: { runCallback: (id: number, data: unknown) => void } })
          .__TAURI_INTERNALS__;
        internals.runCallback(id, { event, id, payload: safeClone(payload) });
      } catch (error) {
        safeConsoleError(`[mockTauri] listener for "${event}" threw`, error);
      }
    }
  };

  const backend = createMockBackend(dispatch);

  const ipcHandler = (cmd: string, payload: unknown): unknown => {
    const args = (payload ?? {}) as Args;
    switch (cmd) {
      case 'plugin:event|listen': {
        // The event name is a Rust String with the JS API charset contract
        // (alphanumeric + `-`/`/`:`/`_`): a non-string name rejects instead
        // of String()-coercing into a bogus subscription, and any other
        // character rejects instead of registering under an unusable name.
        const eventName = validateEventName('plugin:event|listen', args.event);
        // The handler id is a Rust u32 callback id: strict integer
        // 0..2^32-1 with NO coercion (a numeric string/bool/null rejects).
        if (typeof args.handler !== 'number' || !Number.isInteger(args.handler)
          || args.handler < 0 || args.handler > 0xffff_ffff) {
          throw new Error('plugin:event|listen: handler must be an unsigned 32-bit integer');
        }
        const id = args.handler;
        // Store the listener's event target (`args.target`, cloned so a
        // later caller mutation cannot re-aim this subscription):
        // `emit_to` delivery matches against it, broadcast ignores it.
        // The target is REQUIRED and must be a valid EventTarget shape
        // (see `isValidEventTarget`): a missing/null/invalid target
        // rejects like the Rust deserialization instead of registering an
        // `Any` listener the caller never asked for.
        let target: unknown;
        try { target = args.target; } catch { target = undefined; }
        if (!isValidEventTarget(target)) throw new Error('plugin:event|listen: target must be a valid EventTarget');
        eventHandlers.set(eventName, [...(eventHandlers.get(eventName) ?? []), { id, target: safeClone(target) }]);
        return id;
      }
      case 'plugin:event|unlisten': {
        const event = validateEventName('plugin:event|unlisten', args.event);
        if (typeof args.eventId !== 'number' || !Number.isInteger(args.eventId)
          || args.eventId < 0 || args.eventId > 0xffff_ffff) {
          throw new Error('plugin:event|unlisten: eventId must be an unsigned 32-bit integer');
        }
        eventHandlers.set(event, (eventHandlers.get(event) ?? []).filter((listener) => listener.id !== args.eventId));
        return null;
      }
      case 'plugin:event|emit': {
        const emitEventName = validateEventName('plugin:event|emit', args.event);
        // No-payload emit serializes to JSON `null` on the real wire: the
        // delivered event payload is `null`, never `undefined`.
        const rawEmitPayload: unknown = args.payload;
        const emitPayload: unknown = rawEmitPayload === undefined ? null : rawEmitPayload;
        // Broadcast emit: every listener for the event receives it.
        dispatch(emitEventName, emitPayload);
        return null;
      }
      case 'plugin:event|emit_to': {
        const emitToEventName = validateEventName('plugin:event|emit_to', args.event);
        // Targeted emit: only listeners whose stored target matches
        // `args.target` receive it (see `targetsMatch`). The target is
        // REQUIRED and must be a valid EventTarget shape (see
        // `isValidEventTarget`): missing/null/invalid rejects like the
        // Rust deserialization instead of degrading to a broadcast.
        let target: unknown;
        try { target = args.target; } catch { target = undefined; }
        if (!isValidEventTarget(target)) throw new Error('plugin:event|emit_to: target must be a valid EventTarget');
        const rawEmitToPayload: unknown = args.payload;
        dispatch(emitToEventName, rawEmitToPayload === undefined ? null : rawEmitToPayload, target);
        return null;
      }
      default:
        return backend.handle(cmd, args);
    }
  };
  // Guarded IPC install + field-by-field repair fallback: `mockIPC`
  // first re-assigns the window internals fields (which throws when a
  // window field is non-configurable) and then assigns each internals
  // field in sequence (one getter-only field aborts the rest). Catch
  // the throw and install the equivalent invoke/callback fields
  // ONE BY ONE on the existing holders (assign, then per-field
  // `defineProperty`, each guarded) — no throw escapes the installer,
  // and every field that can land does.
  try {
    mockIPC(ipcHandler);
  } catch {
    try {
      const callbacksMap = new Map<number, (data: unknown) => void>();
      const unregisterCallback = (id: unknown): void => {
        try { callbacksMap.delete(id as number); } catch { /* already gone */ }
      };
      const registerCallback = (callback: (data: unknown) => void): number => {
        let identifier = callbacksMap.size + 1;
        try {
          identifier = window.crypto.getRandomValues(new Uint32Array(1))[0];
        } catch { /* fall back to the sequential id */ }
        while (callbacksMap.has(identifier)) identifier += 1;
        callbacksMap.set(identifier, (data: unknown) => { callback?.(data); });
        return identifier;
      };
      const runCallback = (id: number, data: unknown): void => {
        const callback = callbacksMap.get(id);
        if (callback) callback(data);
      };
      const invokeFn = async (cmd: string, payload?: unknown): Promise<unknown> => ipcHandler(cmd, payload);
      const unregisterListener = (_event: unknown, id: unknown): void => { unregisterCallback(id); };
      repairInternalsField('invoke', invokeFn);
      repairInternalsField('transformCallback', registerCallback);
      // Readback-check `transformCallback` BEFORE swapping the registry:
      // `registerCallback` writes into THIS install's `callbacksMap`, while
      // `runCallback`/`unregisterCallback`/`callbacks` only stay consistent
      // with it if the live transform actually IS `registerCallback`. If the
      // transform field could not land (non-configurable field, hostile
      // holder), the pre-existing transform still registers into the OLD
      // registry — swapping `runCallback`/`callbacks` underneath it would
      // strand every registration (runCallback would read an empty map).
      // Only a landed transform (read back identical) earns the swap.
      let transformCallbackLanded = false;
      try {
        const holder: unknown = (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
        transformCallbackLanded = !!holder
          && (typeof holder === 'object' || typeof holder === 'function')
          && (holder as { transformCallback?: unknown }).transformCallback === registerCallback;
      } catch { transformCallbackLanded = false; }
      if (transformCallbackLanded) {
        repairInternalsField('unregisterCallback', unregisterCallback);
        repairInternalsField('runCallback', runCallback);
        repairInternalsField('callbacks', callbacksMap);
        repairEventField('unregisterListener', unregisterListener);
      }
    } catch { /* field repair is best-effort per field; never throw out */ }
  }
}

/** Reset the browser-preview mocks to a FRESH singleton: clear the Tauri
 *  mock internals (`clearMocks`, plus deleting the internals objects
 *  themselves so the next install recreates them) and reinstall a brand
 *  new backend + event bus under `currentLabel` (default `'main'`; the
 *  tray passes `'tray-popover'`, which becomes the current window label
 *  instead of `'main'`). Safe to call when nothing is installed. */
export function resetBrowserPreviewMocks(currentLabel: string = 'main'): Promise<void> {
  if (typeof window === 'undefined') {
    return Promise.resolve();
  }
  try { clearMocks(); } catch { /* field deletion below still runs */ }
  try {
    const internalsWindow = window as unknown as Record<string, unknown>;
    try { delete internalsWindow.__TAURI_INTERNALS__; } catch { /* non-configurable: field deletes below */ }
    try { delete internalsWindow.__TAURI_EVENT_PLUGIN_INTERNALS__; } catch { /* non-configurable */ }
    const internals = internalsWindow.__TAURI_INTERNALS__ as Record<string, unknown> | undefined;
    if (internals && typeof internals === 'object') {
      delete internals.invoke;
      delete internals.convertFileSrc;
      delete internals.metadata;
      delete internals.transformCallback;
      delete internals.unregisterCallback;
      delete internals.runCallback;
      delete internals.callbacks;
    }
  } catch { /* the installer below re-checks invoke presence */ }
  // Return (await) the installer promise: the synchronous install lands
  // immediately as before, but callers awaiting the reset also wait out
  // the invoke version probe (a dead/undefined-resolving invoke forces
  // its reinstall before this settles) instead of racing it.
  return installBrowserPreviewMocksIfNeeded(currentLabel);
}
