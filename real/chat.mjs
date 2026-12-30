import { launch, attach, targets, sleep, OUT } from './cdp.mjs';
import { execSync } from 'node:child_process';
import { writeFileSync } from 'node:fs';
const log = []; const note = (k, v) => { log.push([k, v]); console.log(k, JSON.stringify(v)); writeFileSync(`${OUT}/log.json`, JSON.stringify(log, null, 1)); };
launch('TruongChat');
const p = await attach();
const fresh = await p.waitText('YOUR NAME', 15000); await sleep(4000);
if (fresh) {
globalThis.setInput = async (sel, text) => { await p.click('css=' + sel); await p.key('a', 'KeyA', 65, 2); await p.type(text); };
await globalThis.setInput('input[aria-label="What should friends call you?"]', 'Sam');
await p.click('Save', { css: 'button' }); await sleep(1500);
await globalThis.setInput('input[aria-label="Group name"]', 'Weekend Hikes');
await p.click('Create Group', { css: 'button.button-primary' }); await sleep(5000);
}
const tray = () => { try { note('tray', execSync('pwsh -File real/tray.ps1 TruongChat').toString().trim().split('\n').slice(-6)); } catch (e) { note('tray failed', String(e.stdout)); } };
const screen = (n) => { try { execSync(`pwsh -File real/screen.ps1 ${OUT}/${n}.png`); } catch (e) { note('screen failed', String(e)); } };
const state = (page) => page.eval(`[...document.querySelectorAll('.mini-view-row')].map(e=>e.innerText.replace(/\\n/g,' ')).concat([...document.querySelectorAll('.mini-view-actions button, .chat-dock button, [class*=dock] button')].map(e=>(e.getAttribute('aria-label')||e.innerText).trim()+(e.disabled?' [off]':'')))`);
tray(); await sleep(2500);
let m;
try { m = await attach((t) => /tray/i.test(t.url), 9222, 15000); } catch (e) { note('no mini view', String(e)); screen('screen'); process.exit(0); }
await m.send('Emulation.clearDeviceMetricsOverride'); screen('screen-idle');
note('mini, no call', await state(m)); await m.shot('1-no-call');
await p.click('Lounge', { optional: true, timeout: 1500 }) || await p.click('Voice', { optional: true, timeout: 1500 }); await sleep(3500);
note('after joining: mini', await state(m)); note('main', await state(p)); await m.shot('2-in-call'); await p.shot('main-in-call');
for (const [label, name] of [['Mute', '3-muted'], ['Unmute', '4-unmuted'], ['Deafen', '5-deafened'], ['Undeafen', '6-undeafened'], ['Unmute', '7-on-again'], ['Share Screen', '8-sharing'], ['Stop Sharing', '9-stopped']]) {
  await m.click(label, { css: 'button', optional: true, timeout: 3000 }); await sleep(label === 'Share Screen' ? 4000 : 1200);
  note('mini pressed ' + label, { mini: await state(m), main: await state(p) }); await m.shot(name);
}
await p.click('Mute microphone', { css: 'button', optional: true, timeout: 3000 }); await sleep(1200);
note('main pressed mute', { mini: await state(m), main: await state(p) }); await m.shot('10-muted-in-main');
await m.click('Leave Call', { css: 'button', optional: true }); await sleep(1500);
note('mini pressed Leave Call', { mini: await state(m), main: await state(p) }); await m.shot('11-left'); await p.shot('main-left'); screen('screen-end');
await p.click('Lounge', { optional: true, timeout: 1500 }); await sleep(2500);
note('joined again (was muted)', { mini: await state(m), main: await state(p) });
await p.eval('location.reload()'); await p.waitText('Lounge', 20000); await sleep(4000);
note('main window reloaded in a call', { main: await state(p) });
process.exit(0);
