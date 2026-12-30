// Runs in the page before the app: answers its backend calls from a scenario (scenarios.js).
(() => {
  const sc = window.__SC[window.__PICK[0]][window.__PICK[1]]();
  const cbs = new Map(); let n = 1; const listeners = [];
  const log = (window.__LOG = []);
  const cmds = {
    settings_all: () => ({}), settings_set: () => null, get_theme: () => null, log_error: (a) => (log.push('log_error ' + JSON.stringify(a)), null),
    'plugin:event|listen': (a) => (listeners.push({ event: a.event, handler: a.handler }), n++),
    'plugin:event|unlisten': () => null, 'plugin:event|emit': () => null, 'plugin:event|emit_to': () => null,
    'plugin:window|is_visible': () => true, 'plugin:window|hide': () => (log.push('hide'), null), 'plugin:webview|hide': () => null,
    ...sc.commands,
  };
  window.__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: 'tray-popover' }, currentWebview: { windowLabel: 'tray-popover', label: 'tray-popover' } },
    transformCallback(cb) { const id = n++; cbs.set(id, cb); return id; },
    unregisterCallback(id) { cbs.delete(id); },
    runCallback(id, d) { cbs.get(id)?.(d); },
    convertFileSrc: (p) => p,
    async invoke(cmd, args) {
      const h = cmds[cmd];
      if (!h) { log.push('no mock: ' + cmd); return null; }
      if (!cmd.startsWith('plugin:') && !/settings_all|get_theme/.test(cmd)) log.push('call ' + cmd + ' ' + JSON.stringify(args ?? {}).slice(0, 160));
      return h(args ?? {});
    },
  };
  window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
  window.__emit = (event, payload) => { for (const l of listeners) if (l.event === event) cbs.get(l.handler)?.({ event, id: 1, payload }); };
  if (sc.api) {
    const real = window.fetch.bind(window);
    window.fetch = async (u, o) => {
      const path = String(u);
      if (!path.startsWith('/api')) return real(u, o);
      const key = Object.keys(sc.api).find((k) => path.startsWith(k));
      const v = key ? sc.api[key] : { status: 404, error: 'not mocked ' + path };
      if (!key) log.push('no api: ' + path);
      if (v && v.error) return new Response(JSON.stringify({ error: { code: v.code ?? 'X', message: v.error } }), { status: v.status ?? 500, headers: { 'Content-Type': 'application/json' } });
      return new Response(JSON.stringify(v), { status: 200, headers: { 'Content-Type': 'application/json' } });
    };
    window.WebSocket = class { static CONNECTING = 0; static OPEN = 1; static CLOSED = 3; readyState = 1; send() {} close() {}
      constructor() { setTimeout(() => { this.onopen?.(); for (const m of sc.socket ?? []) this.onmessage?.({ data: JSON.stringify(m) }); }, 30); } };
  }
  window.__AFTER = sc.after ?? [];
  document.addEventListener('DOMContentLoaded', () => { document.documentElement.style.background = '#0c0c0c'; });
})();
