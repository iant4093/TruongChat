// node shoot.mjs <dist root> <out>: pictures and layout notes of every mini view in every scenario.
import { createServer } from 'node:http';
import { readFileSync, existsSync, mkdirSync, readdirSync, writeFileSync } from 'node:fs';
import { join, extname, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import playwright from 'playwright';
const here = dirname(fileURLToPath(import.meta.url));
const [root, out] = process.argv.slice(2);
const mac = process.platform === 'darwin';
const heights = JSON.parse(readFileSync(join(here, 'heights.json'), 'utf8'));
const src = readFileSync(join(here, 'scenarios.js'), 'utf8'), inject = readFileSync(join(here, 'page.js'), 'utf8');
globalThis.window = globalThis; (0, eval)(src);
const types = { '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css', '.svg': 'image/svg+xml', '.png': 'image/png' };
const browser = mac ? await playwright.webkit.launch() : await playwright.chromium.launch(process.platform === 'win32' ? { channel: 'msedge' } : {});
const notes = {};
for (const set of readdirSync(root).sort()) { // e.g. TruongChat-before
  const [app, when] = set.split('-');
  const dir = join(root, set);
  const server = createServer((q, r) => { const f = join(dir, new URL(q.url, 'http://x').pathname); if (!existsSync(f) || f.endsWith('/')) { r.writeHead(404); return r.end(); } r.writeHead(200, { 'Content-Type': types[extname(f)] ?? 'application/octet-stream' }); r.end(readFileSync(f)); });
  await new Promise((d) => server.listen(0, '127.0.0.1', d));
  const height = heights[app]?.[when] ?? heights[app]?.after ?? 440;
  for (const name of Object.keys(window.__SC[app] ?? {})) {
    const ctx = await browser.newContext({ viewport: { width: 360, height }, deviceScaleFactor: 2 });
    const page = await ctx.newPage(); const errs = [];
    page.on('pageerror', (e) => errs.push(String(e))); page.on('console', (m) => m.type() === 'error' && errs.push(m.text()));
    await page.addInitScript(`${src};window.__PICK=${JSON.stringify([app, name, when])};${inject}`);
    await page.goto(`http://127.0.0.1:${server.address().port}/tray.html`);
    await page.waitForTimeout(700);
    await page.evaluate(() => { for (const [e, x] of window.__AFTER) window.__emit(e, x); });
    await page.waitForTimeout(250);
    for (const label of window.__CLICK[`${app}/${name}`] ?? []) { await page.getByText(label, { exact: true }).first().click({ timeout: 3000 }).catch((e) => errs.push('click ' + label)); await page.waitForTimeout(400); }
    await page.mouse.move(1, 1); await page.waitForTimeout(350);
    mkdirSync(join(out, app), { recursive: true });
    await page.screenshot({ path: join(out, app, `${name}-${when}.png`) });
    notes[`${app}/${name}/${when}`] = { ...(await page.evaluate(() => {
      const r = (e) => { const b = e.getBoundingClientRect(); return [Math.round(b.width), Math.round(b.height)]; };
      const body = document.querySelector('.mini-view-body, .tray-card-scroll, .tray-wallpaper-content');
      const lines = [...document.querySelectorAll('.mini-view-row, .property-row, .tray-url-row')].map((e) => [r(e)[1], e.innerText.replace(/\s*\n\s*/g, ' | ')]);
      const cut = [...document.querySelectorAll('#tray-root *')].filter((e) => e.scrollWidth > e.clientWidth + 1 && getComputedStyle(e).overflowX !== 'visible' && e.clientWidth > 0).map((e) => (e.innerText || '').slice(0, 70) + (e.closest('[title]') ? '' : '  [no tooltip]'));
      return { scrolls: body ? body.scrollHeight - body.clientHeight : null, page: document.documentElement.scrollHeight - innerHeight, buttons: [...document.querySelectorAll('button')].map((e) => `${(e.innerText || e.ariaLabel || '').trim()} ${r(e).join('x')}`), rows: lines, cut, log: window.__LOG.filter((l) => /no mock|no api|log_error/.test(l)) };
    })), errs };
    await ctx.close();
  }
  server.close();
}
await browser.close();
writeFileSync(join(out, 'notes.json'), JSON.stringify(notes, null, 1));
