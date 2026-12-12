// Temporary: swaps the browser-preview sample thumbnails for real photos from the
// public Ian Truong Photography album API, only on the CI runner. Never committed to main.
import fs from 'node:fs';
import path from 'node:path';
import sharp from 'sharp';

const root = process.cwd();
const outAll = path.join(root, 'shots-out', 'all');
const pub = path.join(root, 'public', 'shots');
fs.mkdirSync(outAll, { recursive: true });
fs.mkdirSync(pub, { recursive: true });

const res = await fetch('https://iantruongphotography.com/api/public/albums?type=photo&limit=100');
if (!res.ok) throw new Error(`albums ${res.status}`);
const body = await res.json();
const albums = (body.items ?? body).filter((a) => a.coverThumbnailUrl && a.coverImageUrl && a.slug);
console.log(`ALBUMS ${albums.length}`);
for (const a of albums) console.log(`ALBUM ${a.slug} | ${a.title} | ${a.category} | ${a.imageCount}`);

async function save(url, file) {
  const r = await fetch(url);
  if (!r.ok) throw new Error(`${url} ${r.status}`);
  fs.writeFileSync(file, Buffer.from(await r.arrayBuffer()));
}

// Thumbnails of every album so the picks can be checked.
for (const a of albums) {
  try { await save(a.coverThumbnailUrl, path.join(outAll, `${a.slug}.jpg`)); } catch (e) { console.log(`THUMBFAIL ${a.slug} ${e.message}`); }
}

const pickFile = path.join(root, 'tools', 'readme-shots', 'pick.json');
const pick = fs.existsSync(pickFile) ? JSON.parse(fs.readFileSync(pickFile, 'utf8')) : {};
const bySlug = new Map(albums.map((a) => [a.slug, a]));
const auto = albums.slice();
const take = (slug) => {
  const a = (slug && bySlug.get(slug)) || auto.shift();
  const i = auto.indexOf(a);
  if (i >= 0) auto.splice(i, 1);
  return a;
};

const photos = (pick.photos ?? []).map(take);
while (photos.length < 4) photos.push(take());
const catalog = (pick.catalog ?? []).map(take);
while (catalog.length < 4) catalog.push(take());
const walls = {};
for (const k of ['scene', 'video', 'web', 'app']) {
  const p = pick[k] ?? {};
  const a = take(p.slug);
  walls[k] = { album: a, title: p.title ?? a.title };
}

const shots = {};
const cache = new Map();
const local = async (a, width) => {
  const key = `${a.slug}-${width}`;
  if (cache.has(key)) return cache.get(key);
  const raw = path.join(pub, `${a.slug}-orig.jpg`);
  if (!fs.existsSync(raw)) await save(a.coverImageUrl, raw);
  const out = path.join(pub, `${key}.jpg`);
  await sharp(raw).rotate().resize(width, width, { fit: 'inside', withoutEnlargement: true }).jpeg({ quality: 86, mozjpeg: true }).toFile(out);
  const uri = `data:image/jpeg;base64,${fs.readFileSync(out).toString('base64')}`;
  cache.set(key, uri);
  return uri;
};
for (const a of [...photos, ...catalog]) {
  shots[a.slug] = await local(a, 1800);
  shots[a.title] = await local(a, 1000);
}
for (const w of Object.values(walls)) shots[w.title] = await local(w.album, 1000);
fs.writeFileSync(path.join(root, 'src', 'dev', 'shots.json'), JSON.stringify(shots, null, 1));

const mockPath = path.join(root, 'src', 'dev', 'mockTauri.ts');
let src = fs.readFileSync(mockPath, 'utf8');
const swap = (from, to) => {
  if (!src.includes(from)) throw new Error(`missing: ${from}`);
  src = src.split(from).join(to);
};
const q = (s) => s.replace(/'/g, "\\'");

swap("import { mockIPC, mockWindows } from '@tauri-apps/api/mocks';",
  "import { mockIPC, mockWindows } from '@tauri-apps/api/mocks';\nimport SHOTS from './shots.json';");
swap('function svgThumb(a: string, b: string, label: string, w = 640, h = 400): string {\n',
  'function svgThumb(a: string, b: string, label: string, w = 640, h = 400): string {\n  const shot = (SHOTS as Record<string, string>)[label];\n  if (shot) return shot;\n');

// Photo queue and current photos.
src = src.replace(/const PHOTO_PALETTE: Array<\[string, string, string\]> = \[[\s\S]*?\n\];/,
  `const PHOTO_PALETTE: Array<[string, string, string]> = [\n${photos.map((a) => `  ['#000', '#000', '${a.slug}'],`).join('\n')}\n];`);

// Public catalog: the first entry is the saved album.
const first = catalog[0];
src = src.replace(/    \['bald-mountain-11-1', 'Bald Mountain 11\/1'[\s\S]*?\['mt-rainier-astro'[^\n]*\n/,
  catalog.map((a) => `    ['${a.slug}', '${q(a.title)}', '${q(a.category ?? 'Photo')}', ${Number(a.imageCount) || 1}, '#000', '#000'],\n`).join(''));
swap("albumSlug: 'bald-mountain-11-1'", `albumSlug: '${first.slug}'`);
swap("displayName: 'Bald Mountain 11/1'", `displayName: '${q(first.title)}'`);
swap("album/bald-mountain-11-1'", `album/${first.slug}'`);
swap('imageCount: 41,', `imageCount: ${Number(first.imageCount) || 1},`);

swap("'Neon Rain City'", `'${q(walls.scene.title)}'`);
swap("'Lo-fi Train Window'", `'${q(walls.video.title)}'`);
swap("'Audio Orb Visualizer'", `'${q(walls.web.title)}'`);
swap("'Audio Orb'", `'${q(walls.web.title)}'`);
swap("'Desktop Aquarium (EXE)'", `'${q(walls.app.title)}'`);
swap("'Desktop Aquarium'", `'${q(walls.app.title)}'`);
src = src.replace(/        return backend\.handle\(cmd, args\);\n    \}\n  \}\);\n\}\s*$/, (m) => m.replace(/\}\s*$/, '  (window as unknown as { __TAURI_INTERNALS__: Record<string, unknown> }).__TAURI_INTERNALS__.convertFileSrc = (p: string) => p;\n}\n'));
if (!src.includes('convertFileSrc = (p: string) => p')) throw new Error('convertFileSrc patch failed');
fs.writeFileSync(mockPath, src);
const picks = { photos: photos.map((a) => a.slug), catalog: catalog.map((a) => a.slug), walls: Object.fromEntries(Object.entries(walls).map(([k, v]) => [k, [v.album.slug, v.title]])) };
fs.writeFileSync(path.join(root, 'tools', 'readme-shots', 'picks.out.json'), JSON.stringify(picks));
console.log('PICKS', JSON.stringify(picks));
