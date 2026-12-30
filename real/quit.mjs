// Is the call still on after the window is closed, after a real Quit, and after a force quit?
import { launch, attach, installed, sleep, OUT } from './cdp.mjs';
import { execSync } from 'node:child_process';
import { writeFileSync } from 'node:fs';
const file = `${OUT}/quit-${process.argv[2]}.json`;
const log = []; const note = (k, v) => { log.push([k, v]); console.log(k, JSON.stringify(v)); writeFileSync(file, JSON.stringify(log, null, 1)); };
const sh = (c) => { try { return execSync(c, { shell: 'pwsh' }).toString().trim(); } catch (e) { return 'failed ' + e.stdout + e.stderr; } };
const procs = () => sh(`Get-CimInstance Win32_Process | Where-Object { $_.Name -like 'truongchat*' } | ForEach-Object { "$($_.ProcessId) " + ($(if ($_.CommandLine -match '--daemon') {'service'} else {'app'})) }`).split(/\r?\n/).filter(Boolean);
const appPid = () => procs().find((l) => l.endsWith(' app'))?.split(' ')[0];
note('version', installed('TruongChat').version);
const open = async () => { launch('TruongChat'); return attach(); };
const invoke = (p, cmd, args = {}) => p.eval(`window.__TAURI_INTERNALS__.invoke(${JSON.stringify(cmd)}, ${JSON.stringify(args)}).catch(e => 'error: ' + JSON.stringify(e))`);
let p = await open();
if (await p.waitText('YOUR NAME', 25000)) {
  const setInput = async (sel, text) => { await p.click('css=' + sel); await p.key('a', 'KeyA', 65, 2); await p.type(text); };
  await sleep(3000); await setInput('input[aria-label="What should friends call you?"]', 'Sam');
  await p.click('Save', { css: 'button' }); await sleep(1500);
  await setInput('input[aria-label="Group name"]', 'Weekend Hikes');
  await p.click('Create Group', { css: 'button.button-primary' }); await sleep(5000);
}
const presence = () => p.eval(`(async()=>{const r=q=>window.__TAURI_INTERNALS__.invoke('daemon_request',{request:q}); try { const g=(await r('ListGroups')).Groups; const v=(await r({GetVoicePresence:{group_id:g[0].id}})).VoicePresence; return v.flatMap(c=>c.participants).length } catch(e) { return 'error: '+JSON.stringify(e) }})()`);
const dock = () => p.eval(`[...document.querySelectorAll('button')].filter(e=>e.getBoundingClientRect().width>0).map(e=>(e.getAttribute('aria-label')||e.innerText).trim()).filter(t=>/leave|mute|call|disconnect/i.test(t))`);
const join = async () => { await p.click('Lounge', { timeout: 15000 }); await sleep(4000); note('in the call', { inCall: await presence(), dock: await dock(), procs: procs() }); await p.shot(`quit-${process.argv[2]}-in-call`); };
const back = async (label) => { p = await open(); await p.waitText('Lounge', 30000); await sleep(5000); note(label, { inCall: await presence(), dock: await dock(), procs: procs() }); await p.shot(`quit-${process.argv[2]}-${label.replace(/\W+/g, '-')}`); };
await join();
// Close to the tray: the call must go on.
note('close asked', await invoke(p, 'plugin:window|close', { label: 'main' })); await sleep(9000);
note('closed to the tray for 9 s', { inCall: await presence().catch(String), dock: await dock().catch(String), procs: procs() });
// A real Quit, through the same path as the menu, the tray and Ctrl+Q; the question is answered with the Enter key on "Quit".
note('quit asked', await Promise.race([invoke(p, 'request_quit'), sleep(3000)])); try { execSync(`pwsh -File real/screen.ps1 ${OUT}/quit-${process.argv[2]}-question.png`); } catch {}
note('question', sh('pwsh -File real/dialog.ps1 Quit')); await sleep(4000);
note('after Quit', procs());
await back('opened after Quit');
if (!(await presence())) await join();
const pid = appPid(); note('force quit', sh(`Stop-Process -Id ${pid} -Force`)); await sleep(9000);
note('after a force quit', procs());
await back('opened after a force quit');
sh("Get-Process truongchat* | Stop-Process -Force"); await sleep(3000);
process.exit(0);
