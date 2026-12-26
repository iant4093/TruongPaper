// Exercise the signed Windows build on a disposable runner. No debug flags in the shipped app.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtemp, mkdir, readFile, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { chromium } from 'playwright-core';

const pid = Number(process.argv[2]);
if (
  process.env.GITHUB_ACTIONS !== 'true' ||
  process.platform !== 'win32' ||
  !Number.isInteger(pid) ||
  pid <= 0
)
  throw Error('This test changes the desktop. Run only on the disposable Windows CI runner.');

const browsers = new Map();
const problems = [];
// Studio and the wallpaper have separate WebView2 profiles. Find their ephemeral
// localhost debugging ports only among the installed process's WebView2 children.
function endpoints() {
  const script = [
    "$edge = @(Get-CimInstance Win32_Process -Filter \"Name='msedgewebview2.exe' AND ParentProcessId=" +
      pid +
      '" | Select-Object -ExpandProperty ProcessId)',
    'netstat.exe -ano -p tcp | ForEach-Object { if ($_ -match "127\\.0\\.0\\.1:(\\d+)\\s+\\S+\\s+LISTENING\\s+(\\d+)\\s*$" -and $edge -contains [int]$Matches[2]) { $Matches[1] } }',
  ].join('\n');
  return (
    execFileSync('pwsh.exe', ['-NoProfile', '-NonInteractive', '-Command', script], {
      encoding: 'utf8',
      windowsHide: true,
      timeout: 12000,
    }).match(/\d+/g) ?? []
  );
}
async function webview(name, ready) {
  const end = Date.now() + 35000;
  let next = 0;
  while (Date.now() < end) {
    if (Date.now() >= next) {
      for (const port of endpoints()) {
        if (browsers.has(port)) continue;
        const url = 'http://127.0.0.1:' + port;
        const info = await fetch(url + '/json/version', {
          signal: AbortSignal.timeout(2000),
        }).catch(() => null);
        if (!info?.ok || !(await info.json()).webSocketDebuggerUrl) continue;
        const browser = await chromium.connectOverCDP(url, { timeout: 10000 });
        browsers.set(port, browser);
        console.log('Connected to WebView2', port);
      }
      next = Date.now() + 4500;
    }
    for (const b of browsers.values()) {
      for (const p of b.contexts().flatMap((c) => c.pages())) {
        if (await p.evaluate(ready).catch(() => false)) {
          console.log('Found', name, p.url());
          p.setDefaultTimeout(15000);
          p.on('pageerror', (e) => problems.push(name + ': ' + e.message));
          p.on('console', (m) => {
            if (m.type() === 'error') console.warn(name, m.text().slice(0, 300));
          });
          return p;
        }
      }
    }
    await delay(300);
  }
  throw Error('Did not find ' + name + ' in the installed app');
}
async function verifyInk(page, expected) {
  await page.waitForFunction(
    (want) => {
      const el = document.querySelector('.cr-art canvas') ?? document.querySelector('canvas');
      if (!el?.width || !el.height) return false;
      const [r, g, b] = el.getContext('2d').getImageData(el.width / 4, el.height / 4, 1, 1).data;
      return Math.abs(r - 14) + Math.abs(g - 108) + Math.abs(b - 195) < 6 === want;
    },
    expected,
    { timeout: 15000 },
  );
}
async function test() {
  const root = await mkdtemp(join(tmpdir(), 'Creator E2E '));
  const app = await webview(
    'Studio',
    () => !!document.querySelector('nav') && !!window.__TAURI_INTERNALS__,
  );
  const ipc = (cmd, args = {}) =>
    app.evaluate(([c, a]) => window.__TAURI_INTERNALS__.invoke(c, a), [cmd, args]);
  const button = (name) => app.getByRole('button', { name, exact: true });
  const click = (name) => button(name).click();
  const field = (label) => app.getByLabel(label, { exact: true });
  const saved = () => app.getByText('Saved', { exact: true }).waitFor();
  const title = 'Light over water';
  await click('Creator');
  await click('New wallpaper');
  await field('Project title').fill(title);
  await click('Add shape');
  await click('Add text');
  await field('Text content').fill('Good morning');
  await click('Add keyframe');
  await field('Playhead').press('End');
  await field('X').fill('1234');
  await field('X').press('Enter');
  const key = field('Keyframe at 10.00s');
  await key.waitFor();
  await click('Undo');
  await key.waitFor({ state: 'detached' });
  await click('Redo');
  await key.waitFor();
  await click('Controls');
  await field('Text content').check();
  await click('Preview');
  await click('Exit preview');
  await saved();
  console.log('Editing, keyframes, undo, preview and autosave passed');

  // Supply the paths a native drop / directory picker would supply, keeping every
  // filesystem operation and all project serialization inside the production IPC.
  const png = await app.evaluate(() => {
    const c = document.createElement('canvas');
    c.width = 16;
    c.height = 9;
    const ctx = c.getContext('2d');
    ctx.fillStyle = '#0e6cc3';
    ctx.fillRect(0, 0, c.width, c.height);
    return c.toDataURL().split(',')[1];
  });
  const path = join(root, 'Blue field.png');
  await writeFile(path, Buffer.from(png, 'base64'));
  await ipc('plugin:event|emit', {
    event: 'tauri://drag-drop',
    payload: { paths: [path], position: { x: 30, y: 30 } },
  });
  await button('Hide Blue field').waitFor();
  await verifyInk(app, true);
  await saved();
  await click('Back to projects');
  await button(title)
    .locator('img')
    .evaluate((img) => img.decode());
  await click(title);
  await verifyInk(app, true);
  const item = (await ipc('library_list_wallpapers')).find((w) => w.title === title);
  assert.ok(item?.wallpaperId);
  const wallpaperId = item.wallpaperId;
  const { project } = await ipc('creator_open', { wallpaperId, copy: false });
  assert.deepEqual(
    project.layers.map((l) => l.kind),
    ['shape', 'text', 'image'],
  );
  assert.equal(project.layers[1].keys[1].x, 1234);
  assert.deepEqual(project.layers[1].controls, ['text']);
  console.log('Native media drop, thumbnail, Library and reopen passed');
  await click('Set wallpaper');
  await button('Live on desktop').waitFor();
  const desktop = await webview(
    'Wallpaper',
    () => typeof window.__truongpaper_creator_update === 'function',
  );
  await verifyInk(desktop, true);
  await click('Hide Blue field');
  await saved();
  await verifyInk(desktop, false);
  await click('Show Blue field');
  await saved();
  await verifyInk(desktop, true);
  console.log('Desktop playback and live updates passed');

  const folder = await ipc('creator_export', { wallpaperId, path: root });
  const metadata = JSON.parse(await readFile(join(folder, 'project.json'), 'utf8'));
  assert.equal(Object.values(metadata.general.properties)[0].value, 'Good morning');
  const imported = await ipc('library_import_local', { path: folder });
  const copy = await ipc('creator_open', { wallpaperId: imported.wallpaperId, copy: true });
  assert.notEqual(copy.wallpaperId, wallpaperId);
  assert.deepEqual(copy.project.layers, project.layers);
  assert.deepEqual(
    await readFile(join(copy.installDir, 'assets', project.layers[2].asset)),
    await readFile(path),
  );
  console.log('Export and import of independent editable project passed');

  const scene = join(root, 'Scene');
  await mkdir(scene);
  await writeFile(
    join(scene, 'project.json'),
    JSON.stringify({ type: 'scene', file: 'scene.json', title: 'Caption' }),
  );
  const source = JSON.stringify({
    general: { orthogonalprojection: { width: 1280, height: 720 } },
    objects: [
      {
        name: 'Caption',
        origin: '500 200 0',
        size: '260 100',
        text: 'Twilight',
        alpha: { value: 0.5, script: 'export function update(v){return v;}' },
      },
    ],
  });
  await writeFile(join(scene, 'scene.json'), source);
  const original = await ipc('library_import_local', { path: scene });
  const report = await ipc('creator_report', { wallpaperId: original.wallpaperId });
  assert.equal(report.editable, 1);
  assert.match(report.notes.join(' '), /script/i);
  const converted = await ipc('creator_open', { wallpaperId: original.wallpaperId, copy: true });
  assert.equal(converted.project.layers[0].text, 'Twilight');
  assert.equal(await readFile(join(scene, 'scene.json'), 'utf8'), source);
  console.log('Scene compatibility report and safe copy passed');
  assert.deepEqual(problems, []);
}
try {
  await test();
} catch (e) {
  for (const b of browsers.values()) {
    for (const p of b.contexts().flatMap((c) => c.pages())) {
      console.log(
        p.url(),
        await p
          .locator('body')
          .innerText({ timeout: 2000 })
          .then((t) => t.slice(0, 1400))
          .catch(() => '(not ready)'),
      );
    }
  }
  console.error(problems);
  throw e;
} finally {
  for (const b of browsers.values()) await b.close();
}
