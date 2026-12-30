// Drives the installed app's real window through WebView2's debugging port and saves pictures.
import { writeFileSync, mkdirSync } from 'node:fs';
import { spawn, execSync } from 'node:child_process';
export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
export const OUT = process.env.SHOTS_OUT || 'out';
mkdirSync(OUT, { recursive: true });

export function installed(product) {
  const q = (v) => {
    for (const root of ['HKCU', 'HKLM'])
      try {
        const o = execSync(`reg query "${root}\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\${product}" /v ${v}`, { stdio: ['ignore', 'pipe', 'ignore'] }).toString();
        return o.split(/REG_\w+\s+/)[1].trim().replace(/^"|"$/g, '');
      } catch {}
  };
  return { dir: q('InstallLocation'), icon: q('DisplayIcon'), bin: q('MainBinaryName'), version: q('DisplayVersion') };
}

export function launch(product, port = 9222, env = {}, args = []) {
  const i = installed(product);
  const exe = i.icon && i.icon.endsWith('.exe') ? i.icon : `${i.dir}\\${i.bin}`;
  console.log('launch', exe, i.version);
  const p = spawn(exe, args, { detached: true, stdio: 'ignore', cwd: i.dir, env: { ...process.env, ...env, WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${port} --remote-allow-origins=*` } });
  p.unref();
  return p;
}

export async function targets(port = 9222) {
  try { return (await (await fetch(`http://127.0.0.1:${port}/json`)).json()).filter((t) => t.type === 'page'); } catch { return []; }
}

export async function attach(match = (t) => !/tray/i.test(t.url), port = 9222, timeout = 40000) {
  const end = Date.now() + timeout;
  let t;
  while (!(t = (await targets(port)).find(match))) {
    if (Date.now() > end) throw new Error('no page: ' + JSON.stringify(await targets(port)));
    await sleep(500);
  }
  console.log('page', t.title, t.url);
  const ws = new WebSocket(t.webSocketDebuggerUrl);
  await new Promise((r, j) => { ws.onopen = r; ws.onerror = j; });
  let id = 0; const wait = new Map();
  ws.onmessage = (m) => { const d = JSON.parse(m.data); if (d.id) { const w = wait.get(d.id); wait.delete(d.id); d.error ? w[1](new Error(JSON.stringify(d.error))) : w[0](d.result); } };
  const send = (method, params = {}) => new Promise((r, j) => { wait.set(++id, [r, j]); ws.send(JSON.stringify({ id, method, params })); });
  const page = {
    send,
    async eval(expr) {
      const r = await send('Runtime.evaluate', { expression: expr, awaitPromise: true, returnByValue: true });
      if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description || r.exceptionDetails.text);
      return r.result.value;
    },
    size: (w = 1280, h = 800, s = 1.25) => send('Emulation.setDeviceMetricsOverride', { width: w, height: h, deviceScaleFactor: s, mobile: false }),
    async shot(name) {
      await page.eval(`document.activeElement?.blur?.()`).catch(() => {});
      await sleep(400);
      const { data } = await send('Page.captureScreenshot', { format: 'png' });
      writeFileSync(`${OUT}/${name}.png`, Buffer.from(data, 'base64'));
      console.log('shot', name);
    },
    // Center of the visible element whose text or label matches (exact first), or of a CSS selector.
    async find(what, { css = 'button,a,[role=button],[role=tab],[role=menuitem],[role=option],label,.nav-item,summary,li,td,span,div', nth = 0 } = {}) {
      return page.eval(`(() => { const w=${JSON.stringify(what)}; const vis=e=>{const r=e.getBoundingClientRect();return r.width>0&&r.height>0&&getComputedStyle(e).visibility!=='hidden'};
        let els; if (w.startsWith('css=')) els=[...document.querySelectorAll(w.slice(4))].filter(vis);
        else { const all=[...document.querySelectorAll(${JSON.stringify(css)})].filter(vis); const t=e=>(e.innerText||'').trim(); const l=e=>e.getAttribute('aria-label')||e.title||'';
          els=all.filter(e=>t(e)===w||l(e)===w); if(!els.length) els=all.filter(e=>t(e).startsWith(w)||l(e).startsWith(w)); if(!els.length) els=all.filter(e=>t(e).includes(w));
          els=els.filter(e=>!els.some(o=>o!==e&&e.contains(o)&&!['BUTTON','A'].includes(e.tagName))); }
        const e=els[${nth}]; if(!e) return null; e.scrollIntoView({block:'nearest'}); const r=e.getBoundingClientRect(); return {x:r.x+r.width/2,y:r.y+r.height/2}; })()`);
    },
    async click(what, opt = {}) {
      const end = Date.now() + (opt.timeout ?? 8000);
      let p; while (!(p = await page.find(what, opt))) { if (Date.now() > end) { console.log('NOT FOUND', what); if (opt.optional) return false; throw new Error('not found: ' + what); } await sleep(300); }
      const b = opt.button ?? 'left', c = opt.count ?? 1;
      await send('Input.dispatchMouseEvent', { type: 'mouseMoved', ...p });
      for (let i = 1; i <= c; i++) { await send('Input.dispatchMouseEvent', { type: 'mousePressed', ...p, button: b, clickCount: i, modifiers: opt.modifiers ?? 0 }); await send('Input.dispatchMouseEvent', { type: 'mouseReleased', ...p, button: b, clickCount: i, modifiers: opt.modifiers ?? 0 }); }
      await sleep(opt.wait ?? 700);
      return true;
    },
    async type(text) { await send('Input.insertText', { text }); await sleep(300); },
    async key(key, code, vk, modifiers = 0) { const text = key === 'Enter' ? '\r' : undefined; await send('Input.dispatchKeyEvent', { type: 'keyDown', key, code, windowsVirtualKeyCode: vk, modifiers, text }); await send('Input.dispatchKeyEvent', { type: 'keyUp', key, code, windowsVirtualKeyCode: vk, modifiers }); await sleep(400); },
    move: (x, y) => send('Input.dispatchMouseEvent', { type: 'mouseMoved', x, y }),
    async outline(name) {
      const o = await page.eval(`(()=>{const vis=e=>{const r=e.getBoundingClientRect();return r.width>0&&r.height>0};return document.body.innerText.slice(0,4000)+'\\n-----\\n'+[...document.querySelectorAll('button,a,input,select,textarea,[role=button],[role=tab],[role=switch],[contenteditable]')].filter(vis).slice(0,150).map(e=>e.tagName+' | '+(e.innerText||'').trim().slice(0,60).replace(/\\n/g,' / ')+' | '+(e.getAttribute('aria-label')||e.title||e.placeholder||'')+' | '+e.className).join('\\n')})()`);
      writeFileSync(`${OUT}/${name}.txt`, o); return o;
    },
    async waitText(t, ms = 60000) { const end = Date.now() + ms; while (Date.now() < end) { if (await page.eval(`document.body.innerText.includes(${JSON.stringify(t)})`)) return true; await sleep(500); } console.log('NEVER SAW', t); return false; },
  };
  await send('Page.enable'); await page.size(); await sleep(1500);
  return page;
}
// 1798599616
