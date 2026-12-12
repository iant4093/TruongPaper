// Temporary: captures the README screenshots from the browser preview on the CI runner.
import fs from 'node:fs';
import { chromium } from 'playwright';

const shots = JSON.parse(fs.readFileSync('tools/readme-shots/picks.out.json', 'utf8'));
const out = 'shots-out';
const base = 'http://localhost:1420';
const browser = await chromium.launch();

async function settle(page) {
  await page.waitForLoadState('networkidle');
  await page.evaluate(async () => {
    await document.fonts.ready;
    await Promise.all([...document.images].map((i) => (i.complete ? null : new Promise((r) => { i.onload = i.onerror = r; }))));
  });
  await page.waitForTimeout(1200);
}

const ctx = await browser.newContext({ viewport: { width: 1044, height: 988 }, deviceScaleFactor: 2, colorScheme: 'dark' });
const page = await ctx.newPage();
page.on('console', (m) => { if (m.type() === 'error') console.log('CONSOLE', m.text()); });
await page.goto(base + '/');
await settle(page);
const snap = async (name) => {
  await settle(page);
  await page.screenshot({ path: `${out}/${name}.jpg`, type: 'jpeg', quality: 84 });
  console.log('SHOT', name);
};
const nav = (label) => page.locator(`button.nav-item[title="${label}"]`).click();

await snap('studio-library');
await page.getByRole('button', { name: `Details for ${shots.walls.scene[1]}` }).click();
await page.waitForTimeout(600);
await snap('scene-inspector');
await page.keyboard.press('Escape');
await page.waitForTimeout(400);
await nav('Photography');
await snap('photos-api');
await nav('Displays');
await snap('monitors-playlists');
await nav('Playlists');
await snap('playlists');
await nav('Settings');
await snap('settings');

const tctx = await browser.newContext({ viewport: { width: 360, height: 480 }, deviceScaleFactor: 2, colorScheme: 'dark' });
const tray = await tctx.newPage();
await tray.goto(base + '/tray.html');
await settle(tray);
await tray.screenshot({ path: `${out}/tray-popover.jpg`, type: 'jpeg', quality: 84 });
console.log('SHOT tray-popover');
await browser.close();
