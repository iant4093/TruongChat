(() => {
  const err = (m) => { throw m; };
  const LONG = 'Weekend trip to Yosemite Valley and Mariposa Grove with everyone';
  // ---------- TruongChat
  const chat = ({ groups = [], channels = [], voice = [], locked = false, health = 'Online', fail } = {}) => () => {
    let v = JSON.parse(JSON.stringify(voice));
    const status = { running: true, protocol_version: 1, peer_id: 'me', device_id: 'd', health, connected_peers: 2, active_groups: groups.length, uptime_secs: 10, relay_url: null };
    const push = () => window.__emit('daemon-event', { VoicePresenceChanged: v[0] });
    return { commands: {
      get_daemon_status: () => status,
      daemon_request: ({ request }) => {
        if (request === 'GetLockStatus') return { LockStatus: { enabled: locked, locked, auto_lock_minutes: 5, failed_attempts: 0, retry_after_ms: 0, storage_encrypted_at_rest: true } };
        if (request === 'ListGroups') return { Groups: groups };
        if (request.ListChannels) return { Channels: channels.filter((c) => c.group_id === request.ListChannels.group_id) };
        if (request.GetVoicePresence) return { VoicePresence: v.filter((s) => s.group_id === request.GetVoicePresence.group_id) };
        return 'Ack';
      },
      tray_quick_action: ({ action }) => {
        if (fail) err(fail);
        const me = v[0]?.participants.find((p) => p.peer_id === 'me'); if (!me) return status;
        if (action === 'toggle_mute') me.muted = !me.muted;
        if (action === 'toggle_deafen') { me.deafened = !me.deafened; if (me.deafened) me.muted = true; }
        if (action === 'toggle_screen_share') { me.screen_sharing = !me.screen_sharing; v[0].active_screen_sharer = me.screen_sharing ? 'me' : null; }
        if (action === 'disconnect_voice') v[0].participants = v[0].participants.filter((p) => p.peer_id !== 'me');
        push(); return status;
      },
    } };
  };
  const g = (id, name, unread) => ({ id, name, icon: null, unread_count: unread, member_count: 4, current_epoch: 1 });
  const p = (peer_id, channel_id, o = {}) => ({ peer_id, channel_id, muted: false, deafened: false, speaking: false, screen_sharing: false, screen_fps: null, screen_resolution: null, joined_at_ms: 1, ...o });
  const snap = (group_id, channel_id, ps) => ({ group_id, channel_id, participants: ps, active_screen_sharer: ps.find((x) => x.screen_sharing)?.peer_id ?? null, loopback_ws_url: null, loopback_ws_token: null });
  const G = [g('g1', 'Friday movie night and board games group', 1204), g('g2', 'Climbing', 3)];
  const C = [{ id: 'v1', group_id: 'g1', name: 'late-night-voice-and-screen-sharing-room', kind: 'Voice' }, { id: 'v2', group_id: 'g1', name: 'Lounge', kind: 'Voice' }];
  // ---------- TruongSync
  const job = (id, title, status, o = {}) => ({ id, kind: 'cloud', title, status, started_at: new Date(Date.now() - 9e5).toISOString(), finished_at: status === 'running' ? null : new Date(Date.now() - 3e5).toISOString(), files_total: 0, files_done: 0, files_skipped: 0, files_failed: 0, bytes_total: 0, bytes_done: 0, summary_json: null, error_message: null, ...o });
  const prof = (id, name, o = {}) => ({ id, name, local_root: '/x', remote_name: 'gdrive', remote_path: 'x', direction: 'two', enabled: true, last_sync_at: new Date(Date.now() - 72e5).toISOString(), pending_upload_count: 0, pending_download_count: 0, pending_bytes: 0, ...o });
  const vol = (label) => ({ mount_path: '/Volumes/' + label, label, volume_uuid: label, is_removable: true, has_dcim: true, writable: true, total_bytes: 1, free_bytes: 1, bus_protocol: 'SD' });
  const sync = ({ jobs = [], profiles = [], vols = [], progress = [], fail } = {}) => () => ({
    commands: { list_jobs: () => jobs, list_cloud_profiles: () => (fail ? err(fail) : profiles), list_volumes: () => vols, get_settings: () => ({}) },
    after: progress.map((x) => ['job-progress', x]),
  });
  const prog = (job_id, stage, message, d, t) => ({ job_id, stage, message, files_done: d, files_total: t, bytes_done: 0, bytes_total: 0, speed_bps: 0 });
  // ---------- TruongStream
  const stream = (o) => () => ({ commands: { get_tray_status: () => ({ camera: 'No camera', viewers: 'Nothing is using the camera', viewer_count: 0, connected: false, streaming: false, sleeping: false, fps: 0, lut: 'None', stream_url: 'http://127.0.0.1:49210/stream.mjpeg', stream_error: null, ...o, ...(window.__PICK?.[2] === 'after' ? { camera: o.camera_name ?? null, viewers: o.viewer_count ?? 0 } : {}) }) } });
  // ---------- TruongClips
  const clips = (o, conn = {}) => () => ({ commands: { get_daemon_status: () => ({ connected: true, error: null, status: o && { state: 'buffering', replay_enabled: true, active_game: null, clips_saved: 0, buffer: { buffered_secs: 60, target_secs: 60 }, health: {}, saves: [], ...o }, ...conn }), trigger_save_replay: () => 'Saving the last 60 seconds of Baldur’s Gate 3 to your library…' } });
  // ---------- TruongLauncher
  const app = (id, o = {}) => ({ id: id.toLowerCase(), name: id, blurb: '', kind: 'desktop', platforms: {}, installable: true, unavailable: null, installedVersion: '1.0.234', latestVersion: '1.0.234', updateAvailable: false, running: false, task: null, error: null, checkError: null, notes: null, lastDownloaded: null, selfUpdates: false, ...o });
  const names = ['TruongPhoto', 'TruongPaper', 'TruongSync', 'TruongStream', 'TruongClips', 'TruongFlix', 'TruongCode', 'TruongChat', 'TruongCleaner'];
  const launcher = (list, fail) => () => ({ commands: { list_apps: () => (fail ? err(fail) : list), check_apps: () => list } });
  // ---------- TruongPaper
  const mon = (id, name, src, o = {}) => ({ monitorId: id, name, width: 3840, height: 2160, scaleFactor: 1, refreshRateHz: 60, isPrimary: id === 'a', isPortrait: false, userPaused: false, activeSource: src, activeWallpaperId: null, ...o });
  const pic = (c1, c2) => 'data:image/svg+xml;utf8,' + encodeURIComponent(`<svg xmlns="http://www.w3.org/2000/svg" width="1600" height="900"><defs><linearGradient id="a" x2="0" y2="1"><stop stop-color="${c1}"/><stop offset="1" stop-color="${c2}"/></linearGradient></defs><rect width="1600" height="900" fill="url(#a)"/><path d="M0 700 400 380 700 640 1000 300 1600 760V900H0Z" fill="#1b2a33"/></svg>`);
  const photo = (o = {}) => ({ id: 'p1', albumSlug: 'joshua-tree', albumUrl: 'https://iantruongphotography.com/album/joshua-tree', filePath: pic('#e9a86b', '#6b4d7a'), width: 6000, height: 4000, bytes: 8388608, featured: true, isFavorite: false, downloadedAt: 1, lastShownAt: 1, ...o });
  const wp = (o = {}) => ({ wallpaperId: 'w1', title: 'Sunset', type: 'video', previewPath: pic('#5c86b8', '#243b55'), installDir: '', bytes: 1.2e9, audioReactive: false, windowsOnly: false, projectJson: {}, userProperties: {}, adjustments: {}, ...o });
  const paper = ({ monitors, status = {}, wallpapers = [], after = [], fail, saveFail } = {}) => () => ({
    commands: { photo_get_status: () => (fail ? err(fail) : { filterMode: 'all', featuredOnly: false, unusedQueue: [], favoritePhotos: [], currentPhotoByMonitor: {}, cachedBytes: 5368709120, maxCacheBytes: 1e10, historyCount: 0, blacklistCount: 0, isRefilling: false, rateLimitRemaining: 1, offline: false, showingCachedOnly: false, ...status }), monitors_list: () => monitors, library_list_wallpapers: () => wallpapers, settings_get: () => ({}) }, after });
  // ---------- TruongPhoto
  const photoApp = ({ sys = {}, queue = {}, state = {}, stats = {}, runtime = {}, auth, socket = [], sysFail } = {}) => () => ({
    commands: {}, api: {
      '/api/auth/status': auth ?? { initialized: true, authenticated: true, server_gate_passed: true, desktop_pin_lock: false, user: { id: 'u', username: 'sam', display_name: 'Sam', role: 'admin', avatar_color: '#888' }, profiles: null },
      '/api/system/info': sysFail ? { error: sysFail, status: 500 } : { version: '1.0.240', platform: 'windows', arch: 'x86_64', hostname: 'studio', port: 38420, lan_urls: ['http://192.168.1.24:38420'], mdns_enabled: true, mdns_active: true, mdns_url: 'http://truongphoto.local:38420', desktop_pin_lock: false, hardware: {}, stats: { asset_count: 48213, folder_count: 10, db_size_bytes: 734003200, ...stats }, power: { sleeping: false, display_asleep: false, session_locked: false, on_battery: false }, throttle: { active: false, reason: null, cpu_usage_percent: 4, on_battery: false }, tailscale_url: null, ...sys },
      '/api/admin/ai/models': { ort_available: true, ort_ep: 'cpu', hardware: {}, state: { paused: false, active_vision_tier: 'balanced', staging_vision_tier: null, ...state }, models: [], queue: { indexed_assets: 48213, pending_assets: 0, ...queue } },
      '/api/chat/runtime': { mode: 'balanced', phase: 'ready', busy: false, active_chat_tier: 'basic', policy: { mode: 'balanced', gpu_layers: 0, cpu_threads: 4, context: 4096, chat_idle_secs: 60, release_on_hide: false, min_appearances: 3, auto_merge: false }, ...runtime },
    }, socket: [{ type: 'heartbeat', uptime_secs: 93784, process_ram_bytes: 734003200, db_size_bytes: 734003200, active_jobs: 0 }, ...socket] });

  window.__SC = {
    TruongChat: {
      idle: chat({ groups: [g('g2', 'Climbing', 3)], channels: C }),
      call: chat({ groups: [g('g1', 'Movie night', 12)], channels: C, voice: [snap('g1', 'v2', [p('me', 'v2'), p('b', 'v2')])] }),
      'call-long': chat({ groups: G, channels: C, voice: [snap('g1', 'v1', [p('me', 'v1', { muted: true, deafened: true, screen_sharing: true }), p('b', 'v1'), p('c', 'v1')])] }),
      'call-error': chat({ groups: G, channels: C, voice: [snap('g1', 'v1', [p('me', 'v1')])], fail: 'Lost connection to TruongChat\'s background service. Please try again.' }),
      locked: chat({ locked: true }),
      offline: chat({ groups: G, health: 'Offline' }),
    },
    TruongFiles: { idle: () => ({ commands: { job_list: () => [] } }), busy: () => ({ commands: { job_list: () => [['Copy · Weekend trip to Yosemite Valley and Mariposa Grove with everyone (4,120 items)', 'running', 45], ['Compress · Client deliverables 2026 final.zip', 'running', null], ['Move · IMG_2041.DNG', 'queued', 0], ['Sync folders · 12 items', 'paused', 80], ['Copy · notes.txt', 'done', 100]].map(([label, status, pct], i) => ({ job_id: i + 1, label, status, pausable: true, bytes_done: pct ?? 5, bytes_total: pct === null ? null : 100, speed_bps: 0, eta_sec: null, detail: '', revision: 1 })) } }) },
    TruongSync: {
      idle: sync({ jobs: [job('1', 'Google Drive', 'succeeded')], profiles: [prof('p', 'Photos')] }),
      empty: sync(),
      long: sync({ jobs: [job('1', 'Import: ' + LONG, 'partial')], vols: [vol('NIKON Z 8'), vol('LUMIX_BACKUP_CARD_256GB')], profiles: [prof('p', 'Photography/2026/Edited exports for clients and family'), prof('q', 'Phone uploads', { pending_upload_count: 128412, pending_download_count: 3321 }), prof('r', 'Documents and scans shared with accountant', { last_sync_at: null })] }),
      busy: sync({ jobs: [job('1', 'Import: ' + LONG, 'running'), job('2', 'Photography/2026/Edited exports for clients and family', 'running'), job('3', 'External backup to Samsung T9 4TB travel drive', 'running', { kind: 'external' }), job('4', 'Phone uploads', 'failed')], profiles: [prof('p', 'Photography/2026/Edited exports for clients and family'), prof('q', 'Phone uploads', { pending_upload_count: 128412 })], vols: [vol('NIKON Z 8')], progress: [prog('1', 'import', 'x', 1204, 9831), prog('2', 'cloud', 'Listing files in Photography/2026/Edited exports for clients and family on Google Drive', 0, 0), prog('3', 'external', 'x', 120412, 238110)] }),
      error: sync({ jobs: [job('1', 'Phone uploads', 'failed')], profiles: [], fail: "couldn't open /Users/sam/Library/Application Support/TruongSync/data/state.db: database disk image is malformed (code 11)" }),
    },
    TruongStream: {
      none: stream({}),
      live: stream({ camera: 'ILCE-7CM2: live', camera_name: 'ILCE-7CM2', viewers: 'In use by 2 apps', viewer_count: 2, connected: true, streaming: true, fps: 59.94, lut: 'S-Log3 to Rec.709' }),
      long: stream({ camera: 'Canon EOS R5 Mark II (USB Video Class capture device): connected', camera_name: 'Canon EOS R5 Mark II (USB Video Class capture device)', viewers: 'Nothing is using the camera', connected: true, lut: 'Kodak Vision3 250D to Rec.709 warm print v2 final.cube' }),
      sleeping: stream({ camera: 'NIKON Z 8: sleeping', camera_name: 'NIKON Z 8', viewers: 'Nothing is using the camera', connected: true, sleeping: true, lut: 'None' }),
      error: stream({ stream_error: 'The camera stopped answering over USB (LIBUSB_ERROR_NO_DEVICE). Check the cable, then turn the camera off and on again.' }),
    },
    TruongClips: {
      idle: clips({}),
      long: clips({ active_game: 'The Elder Scrolls V: Skyrim Special Edition - Anniversary Upgrade', clips_saved: 1284, buffer: { buffered_secs: 34, target_secs: 300 }, facecam: { state: 'live' } }),
      recording: clips({ state: 'recording_session', recording_secs: 8130, active_game: 'Counter-Strike 2', clips_saved: 12, facecam: { state: 'unavailable' } }),
      paused: clips({ state: 'paused_sensitive_window', replay_pause: 'privacy', active_game: 'Rocket League' }),
      permission: clips({ screen_permission_missing: true }),
      saved: clips({ active_game: 'Baldur’s Gate 3' }),
      off: clips(null, { connected: false, error: 'The recorder isn\'t running: could not connect to \\\\.\\pipe\\truongclips-daemon (os error 2). Open TruongClips to start it.' }),
    },
    TruongLauncher: {
      idle: launcher(names.slice(0, 6).map((n) => app(n))),
      busy: launcher(names.map((n, i) => app(n, [{ updateAvailable: true, latestVersion: '1.0.241', running: true }, { task: { action: 'downloading', downloaded: 45, total: 100 } }, { task: { action: 'quitting', downloaded: 0, total: null } }, { error: 'x' }, { updateAvailable: true, latestVersion: '1.0.266' }, { running: true }, {}, { task: { action: 'uninstalling', downloaded: 0, total: null } }, { updateAvailable: true, latestVersion: '1.0.77' }][i]))),
      empty: launcher([]),
      error: launcher([], 'Couldn\'t check for updates: error sending request for url (https://api.github.com/repos/iant4093/TruongPhoto/releases/latest)'),
    },
    TruongPaper: {
      photo: paper({ monitors: [mon('a', 'Studio Display', { kind: 'photo_api' })], status: { currentPhotoByMonitor: { a: photo() }, albumTitles: { 'joshua-tree': 'Joshua Tree' } } }),
      long: paper({ monitors: [mon('a', '\\\\.\\DISPLAY1 - LG UltraGear 27GP950-B (NVIDIA GeForce RTX 5090)', { kind: 'photo_api' }), mon('b', 'Built-in Retina Display', { kind: 'none' })], status: { offline: true, currentPhotoByMonitor: { a: photo({ isFavorite: true, albumSlug: 'x' }) }, albumTitles: { x: 'Autumn colors along the Eastern Sierra from Bishop Creek to June Lake Loop, 2026' } } }),
      playlist: paper({ monitors: [mon('a', 'Studio Display', { kind: 'playlist', playlistId: 'l' }, { activeWallpaperId: 'w1', userPaused: true }), mon('b', 'DELL U2723QE', { kind: 'none' })], wallpapers: [wp({ title: '[4K] Cyberpunk City Rain Ambience — Ultra Detailed Night Drive Loop with Audio Visualizer (Remastered)' })] }),
      loaderror: paper({ monitors: [mon('a', 'Studio Display', { kind: 'workshop', wallpaperId: 'w1' }, { activeWallpaperId: 'w1' })], wallpapers: [wp({ title: '[4K] Cyberpunk City Rain Ambience — Ultra Detailed Night Drive Loop with Audio Visualizer (Remastered)' })], after: [['wallpaper://error', { monitorId: 'a', wallpaperId: 'w1', message: 'Could not decode C:\\Program Files (x86)\\Steam\\steamapps\\workshop\\content\\431960\\2891234567\\scene.pkg' }]] }),
      empty: paper({ monitors: [mon('a', 'Studio Display', { kind: 'none' })] }),
      noalbums: paper({ monitors: [mon('a', 'Studio Display', { kind: 'photo_api' })], status: { noAlbumsSelected: true } }),
      error: paper({ monitors: [mon('a', 'Studio Display', { kind: 'none' })], fail: 'failed to open C:\\Users\\sam\\AppData\\Local\\TruongPaper\\data\\library.db: database is locked (os error 33)' }),
    },
    TruongPhoto: {
      idle: photoApp(),
      long: photoApp({ sys: { tailscale_url: 'https://studio-workstation-main.tail4c2f91.ts.net', lan_urls: ['http://192.168.1.24:38420', 'http://10.0.0.4:38420'], throttle: { active: true, reason: 'fullscreen', cpu_usage_percent: 4, on_battery: false } }, stats: { asset_count: 1284213, db_size_bytes: 18253611008 }, queue: { indexed_assets: 1104213, pending_assets: 180000 }, state: { paused: true }, runtime: { mode: 'gaming', policy: { mode: 'gaming' } }, socket: [] }),
      signedout: photoApp({ auth: { initialized: true, authenticated: false, server_gate_passed: true, desktop_pin_lock: false, user: null, profiles: null } }),
      setup: photoApp({ auth: { initialized: false, authenticated: false, server_gate_passed: false, desktop_pin_lock: false, user: null, profiles: null } }),
      offline: photoApp({ sysFail: 'Could not read the library database at C:\\Users\\sam\\AppData\\Local\\TruongPhoto\\data\\library.db (disk I/O error)' }),
      qr: photoApp(),
    },
  };
  // Buttons pressed before the picture, by label.
  window.__CLICK = { 'TruongClips/saved': ['Save Replay'], 'TruongChat/call-error': ['Mute'], 'TruongPhoto/qr': ['QR'], 'TruongPaper/loaderror': ['Show details'] };
})();
