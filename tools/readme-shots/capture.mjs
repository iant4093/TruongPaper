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
page.on('console', (m) => { if (m.type() === 'error' || m.type() === 'warning') console.log('CONSOLE', m.type(), m.text().slice(0, 300)); });
page.on('pageerror', (e) => console.log('PAGEERROR', e.message.slice(0, 300)));
for (let attempt = 0; attempt < 4; attempt++) {
  await page.goto(base + '/');
  try { await page.waitForSelector('button.nav-item', { timeout: 30000 }); break; } catch { console.log('RETRY load', attempt); }
}
await settle(page);
const snap = async (name) => {
  await settle(page);
  await page.screenshot({ path: `${out}/${name}.jpg`, type: 'jpeg', quality: 84 });
  console.log('SHOT', name);
};
const nav = async (label) => { try { await page.locator(`button.nav-item[title="${label}"]`).click({ timeout: 8000 }); } catch (e) { console.log('FAIL nav', label, e.message.split('\n')[0]); } };

await snap('studio-library');
try {
  const titles = await page.locator('.wallpaper-title').allInnerTexts();
  console.log('CARDS', JSON.stringify(titles));
  const card = page.locator('article.wallpaper-card', { hasText: shots.walls.scene[1] }).first();
  await card.scrollIntoViewIfNeeded({ timeout: 5000 });
  await card.locator('.wallpaper-details-button').click({ timeout: 5000 });
  await page.waitForTimeout(600);
  await snap('scene-inspector');
} catch (e) { console.log('FAIL scene-inspector', e.message.split('\n')[0]); }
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
tray.on('pageerror', (e) => console.log('TRAYERROR', e.message.slice(0, 300)));
await tray.goto(base + '/tray.html');
await tray.waitForTimeout(5000);
await settle(tray);
await tray.screenshot({ path: `${out}/tray-popover.jpg`, type: 'jpeg', quality: 84 });
console.log('SHOT tray-popover');
await browser.close();
