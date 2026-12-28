// Exercise the packaged Windows build on a disposable runner. No debug flags in the shipped app.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtemp, mkdir, readFile, readdir, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { chromium } from 'playwright-core';

const pid = Number(process.argv[2]);
if (
  process.env.GITHUB_ACTIONS !== 'true' ||
  process.env.RUNNER_ENVIRONMENT !== 'github-hosted' ||
  process.platform !== 'win32' ||
  !Number.isInteger(pid) ||
  pid <= 0
)
  throw Error('This test changes the desktop. Run only on the disposable Windows CI runner.');

const browsers = new Map();
const problems = [];
// Studio and the wallpaper have separate WebView2 profiles. Find their ephemeral
// localhost debugging ports only among the installed process's WebView2 children.
async function endpoints() {
  // WebView2 records the bound port in the profile even when Windows starts
  // the runtime through a broker and the browser isn't a direct child.
  const local = process.env.LOCALAPPDATA;
  const ports = new Set();
  for (const dir of [
    join(local, 'com.iantruong.truongpaper'),
    join(local, 'TruongPaper', 'data', 'wallpaper-webview'),
  ]) {
    for (const sub of ['EBWebView', '']) {
      const path = join(dir, sub, 'DevToolsActivePort');
      const file = await readFile(path, 'utf8').catch(() => null);
      const port = file?.split(/\r?\n/)[0]?.trim();
      if (port && /^\d+$/.test(port)) ports.add(port);
    }
  }
  if ([...ports].some((port) => !browsers.has(port))) return ports;
  const script = [
    "$edge = @(Get-CimInstance Win32_Process -Filter \"Name='msedgewebview2.exe' AND ParentProcessId=" +
      pid +
      '" | Select-Object -ExpandProperty ProcessId)',
    'netstat.exe -ano -p tcp | ForEach-Object { if ($_ -match "127\\.0\\.0\\.1:(\\d+)\\s+\\S+\\s+LISTENING\\s+(\\d+)\\s*$" -and $edge -contains [int]$Matches[2]) { $Matches[1] } }',
  ].join('\n');
  const fromProcess =
    execFileSync('pwsh.exe', ['-NoProfile', '-NonInteractive', '-Command', script], {
      encoding: 'utf8',
      windowsHide: true,
      timeout: 12000,
    }).match(/\d+/g) ?? [];
  return new Set([...ports, ...fromProcess]);
}
async function webview(name, ready) {
  const end = Date.now() + 35000;
  let next = 0;
  while (Date.now() < end) {
    if (Date.now() >= next) {
      for (const port of await endpoints()) {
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
  console.log('Debugging endpoints for the test process:', [...(await endpoints())]);
  throw Error('Did not find ' + name + ' in the installed app');
}
// Poll from Node. A desktop paused by the user withholds both animation
// callbacks and JS timers, but must still display the selected still.
async function verifyInk(page, expected) {
  const end = Date.now() + 12000;
  let rgb;
  do {
    rgb = await page.evaluate(() => {
      const el = document.querySelector('.cr-art canvas') ?? document.querySelector('canvas');
      if (!el?.width || !el.height) return [];
      return Array.from(el.getContext('2d').getImageData(el.width / 4, el.height / 4, 1, 1).data);
    });
    const [r, g, b] = rgb;
    if (expected === 'red' && r > 180 && g < 80 && b < 80) return;
    if (expected === 'green' && g > 180 && r < 80 && b < 80) return;
    if (expected === true && Math.abs(r - 14) + Math.abs(g - 108) + Math.abs(b - 195) < 6) return;
    if (expected === false && Math.abs(r - 16) + Math.abs(g - 21) + Math.abs(b - 33) < 6) return;
    await delay(100);
  } while (Date.now() < end);
  console.warn(
    'Unexpected canvas',
    await page.evaluate(() => {
      const canvas = document.querySelector('.cr-art canvas') ?? document.querySelector('canvas');
      return {
        visibility: document.visibilityState,
        viewport: [innerWidth, innerHeight, devicePixelRatio],
        canvas: [canvas?.width, canvas?.height],
        resources: performance
          .getEntriesByType('resource')
          .slice(-8)
          .map((r) => [r.name, r.responseStatus, r.decodedBodySize]),
        layers: JSON.parse(document.getElementById('project')?.textContent || 'null')?.layers?.map(
          (l) => [l.kind, l.hidden, l.asset, l.width, l.height],
        ),
      };
    }),
  );
  throw Error(page.url() + ' expected ' + expected + ' but saw ' + JSON.stringify(rgb));
}
async function directManipulation(page) {
  const art = page.locator('.cr-art canvas');
  await art.waitFor();
  const canvas = await art.boundingBox();
  assert.ok(canvas?.width > 200 && canvas.height > 100, 'Visible editor canvas');
  const x = Math.round(canvas.x + canvas.width / 2);
  const y = Math.round(canvas.y + canvas.height / 2);
  const field = (name) => page.getByLabel(name, { exact: true });
  const button = (name) => page.getByRole('button', { name, exact: true });
  const down = async (x, y) => {
    await page.mouse.move(x, y);
    await page.mouse.down();
  };
  await down(x, y);
  await page.mouse.move(x + 45, y + 1, { steps: 5 });
  await page.locator('.cr-guide-y').waitFor({ timeout: 3000 });
  await page.mouse.up();
  assert.ok(Number(await field('X').inputValue()) > 960, 'Shape moved');
  assert.equal(Number(await field('Y').inputValue()), 540, 'Snapped to center');
  await button('Undo').click();
  assert.equal(Number(await field('X').inputValue()), 960, 'One undo for whole drag');
  await page.mouse.move(x, y);
  await page.mouse.wheel(0, -120);
  await page.waitForFunction(
    (width) => document.querySelector('.cr-art').getBoundingClientRect().width > width + 5,
    canvas.width,
  );
  await button('Fit and recenter').click();
  await page.locator('.cr-stage').focus();
  await page.keyboard.down('Space');
  await down(x, y);
  await page.mouse.move(x + 36, y + 30, { steps: 5 });
  await page.mouse.up();
  await page.keyboard.up('Space');
  const shifted = await art.boundingBox();
  assert.ok(shifted && Math.abs(shifted.x - canvas.x - 36) < 2, 'Space-drag pans canvas');
  assert.equal(Number(await field('X').inputValue()), 960, 'Pan left shape unchanged');
  await button('Fit and recenter').click();
  const handle = field('Resize layers');
  const divider = await handle.boundingBox();
  const before = Number(await handle.getAttribute('aria-valuenow'));
  await down(divider.x + divider.width / 2, divider.y + 50);
  await page.mouse.move(divider.x + divider.width / 2 + 20, divider.y + 50, { steps: 4 });
  await page.mouse.up();
  assert.ok(Number(await handle.getAttribute('aria-valuenow')) > before, 'Panel resize');
  await handle.dblclick();
  await page.mouse.click(x, y, { button: 'right' });
  await page.getByRole('menuitem', { name: 'Rename', exact: true }).click();
  await field('Rename layer').fill('Backdrop');
  await field('Rename layer').press('Enter');
  await button('Hide Backdrop').waitFor();
  console.log(
    'Real mouse snap, grouped undo, zoom, Space drag, panel resize, context menu and inline rename passed',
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
  await directManipulation(app);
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
  await click('Expand timeline');
  await field('Text Position Keyframe at 10.00s').click();
  await app.keyboard.press('Control+c');
  await field('Time in seconds').fill('3.525');
  await field('Time in seconds').press('Enter');
  await app.keyboard.press('Control+v');
  const pasted = field('Text Position Keyframe at 3.525s');
  await pasted.waitFor();
  await app.keyboard.press('Delete');
  await pasted.waitFor({ state: 'detached' });
  await field('Text Position Keyframe at 10.00s').waitFor();
  await click('Collapse timeline');
  console.log('Real keyboard copy, time entry, paste and Delete preserved the layer');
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
  const drop = (file) =>
    ipc('plugin:event|emit', {
      event: 'tauri://drag-drop',
      payload: { paths: [file], position: { x: 30, y: 30 } },
    });
  await drop(path);
  await button('Hide Blue field').waitFor();
  await verifyInk(app, true);
  await saved();
  await click('Back to projects');
  await button(title)
    .locator('img')
    .evaluate((img) => img.decode());
  await button(title).evaluate(async (project) => {
    const current = Array.from(document.querySelectorAll('button')).find(
      (b) => b.textContent.trim() === 'Current wallpaper',
    );
    project.click();
    await new Promise((resolve) => setTimeout(resolve, 0));
    if (!current.disabled && !document.querySelector('.cr-editor'))
      throw Error('Current wallpaper still interactive while opening a project');
  });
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
  // Isolate explicit pause/resume from fullscreen and battery policy in the VM.
  await ipc('settings_update', {
    settings: { pauseOnFullscreen: false, pauseOnMaximized: false, batteryPolicy: 'continue' },
  });
  const pause = (paused) => ipc('playback_set_paused', { monitorId: null, paused });
  await pause(true);
  await click('Set wallpaper');
  await button('Applied · paused').waitFor();
  const desktop = await webview(
    'Wallpaper',
    () => typeof window.__truongpaper_creator_update === 'function',
  );
  const onDesktop = async (color) => {
    try {
      await verifyInk(desktop, color);
    } catch (error) {
      // Still test export and scene conversion, then fail the entire check.
      problems.push(error.message);
      console.error(error.message);
    }
  };
  console.log('Active displays', await ipc('monitors_list'));
  await onDesktop(true);
  await click('Hide Blue field');
  await saved();
  await onDesktop(false);
  await pause(false);
  await button('Live on desktop').waitFor();
  await click('Show Blue field');
  await saved();
  await onDesktop(true);
  if (!problems.length) console.log('Desktop playback and live updates passed');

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

  // A silent 96×54 VP8 clip recorded from a canvas filled red and then
  // green. Test decoding independent of the VM's recording support.
  const movie = join(root, 'Colors.webm');
  const clip = await readFile(new URL('../tests/fixtures/creator-colors.webm', import.meta.url));
  await writeFile(movie, clip);
  await drop(movie);
  await button('Hide Colors').waitFor();
  await verifyInk(app, 'red');
  await saved();
  await onDesktop('red');
  await onDesktop('green');
  const assets = join(item.installDir, 'assets');
  assert.ok((await readdir(assets)).some((name) => name.endsWith('.webm')));
  await click('Delete layer');
  await saved();
  await onDesktop(true);
  assert.ok((await readdir(assets)).some((name) => name.endsWith('.webm')));
  await click('Undo');
  await button('Hide Colors').waitFor();
  await verifyInk(app, 'red');
  await click('Redo');
  await button('Hide Colors').waitFor({ state: 'detached' });
  await saved();
  if (!problems.length) console.log('Video decode, live playback, removal and Undo passed');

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
        brightness: 0,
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
  await click('Back to projects');
  const end = Date.now() + 5000;
  while (Date.now() < end && (await readdir(assets)).length !== 1) await delay(100);
  assert.deepEqual(await readdir(assets), [project.layers[2].asset]);
  assert.deepEqual(await readFile(movie), clip);
  console.log('Removed unused project media and preserved the original');
  // Let Studio release its view while the wallpaper keeps running. A second
  // launch must reach the original process and rebuild a responsive gallery.
  await app.locator('.cr-gallery').waitFor();
  const visible = () => ipc('plugin:window|is_visible', { label: 'main' });
  assert.equal(await visible(), true, 'Studio was hidden before clicking Close');
  await click('Close window');
  const hideDeadline = Date.now() + 7000;
  while (await visible()) {
    assert.ok(Date.now() < hideDeadline, 'The native Studio window never hid');
    await delay(100);
  }
  console.log(
    'Native Studio hidden, document state',
    await app.evaluate(() => document.visibilityState),
  );
  const dormantDeadline = Date.now() + 40000;
  while (await app.evaluate(() => !!document.querySelector('.cr-gallery'))) {
    assert.ok(Date.now() < dormantDeadline, 'Hidden Studio did not release the gallery');
    await delay(250);
  }
  assert.equal(await visible(), false, 'Studio reopened before the second launch');
  console.log('Verified hidden Studio unmounted the gallery before relaunch');
  execFileSync(join(process.env.LOCALAPPDATA, 'TruongPaper', 'truongpaper.exe'), [], {
    timeout: 12000,
    windowsHide: true,
  });
  await app.waitForFunction(() => !document.hidden && document.querySelector('.cr-gallery'));
  assert.equal(await visible(), true, 'Second launch did not restore the native window');
  assert.ok((await ipc('monitors_list')).some((m) => m.activeWallpaperId === wallpaperId));
  await onDesktop(true);
  await click('Library');
  await app.getByRole('searchbox', { name: 'Search library' }).waitFor();
  console.log('The running wallpaper survived dormant Studio and a second launch');

  // Reload Studio to refresh its Library with the item imported via native IPC.
  await app.reload();
  await click('Creator');
  await click('Import');
  await app
    .getByRole('dialog', { name: 'Import into Creator' })
    .getByText('Caption', { exact: true })
    .click();
  await click('Open a copy');
  await click('Caption');
  assert.equal(await field('Text content').inputValue(), 'Twilight');
  await field('Text content').fill('Dusk');
  await saved();
  const converted = (await ipc('library_list_wallpapers')).find(
    (w) => w.wallpaperId.startsWith('local:creator-') && w.wallpaperId !== wallpaperId,
  );
  assert.ok(converted);
  const edited = await ipc('creator_open', { wallpaperId: converted.wallpaperId, copy: false });
  assert.equal(edited.project.layers[0].text, 'Dusk');
  assert.equal(edited.project.layers[0].color, '#000000');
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
