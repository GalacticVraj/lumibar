// Dev server for the board page: serves ../index.html at /board and fakes the API from
// ../mock-state.json (set/act mutate an in-memory copy). 127.0.0.1 only, token "dev".
//   node assets/board/dev/server.js [port] [hour]      (default 8765, the real time)
'use strict';
const http = require('http');
const fs = require('fs');
const path = require('path');

const ROOT = path.join(__dirname, '..');
const PORT = Number(process.argv[2]) || 8765;
const TOKEN = 'dev';

// Shift the mock's timestamps so "now", events and sessions line up with the real clock.
const mock = JSON.parse(fs.readFileSync(path.join(ROOT, 'mock-state.json'), 'utf8'));
const at = process.argv[3] ? new Date().setHours(Number(process.argv[3]), 24, 0, 0) : Date.now(); // optional hour of day
const lag = Date.now() - at;
const shift = Math.floor(at / 1000) - mock.now;
for (const e of mock.calendar.events) { e.start += shift; e.end += shift; }
for (const s of mock.claude.sessions) s.since += shift;
const S = mock;
const started = Date.now();

const RANGES = {
  icon_size: [32, 64], magnification: [1, 2], spacing: [0, 16], radius: [4, 30], blur: [0, 1],
  transparency: [0, 1], shadows: [0, 1], animation_speed: [0.5, 2], eye_interval_min: [10, 60],
  eye_break_secs: [10, 60], battery_limit: [60, 100], duck_level: [0, 60], corners_delay_ms: [100, 1000],
  guard_threshold_gb: [0.5, 8],
};
const NOT_SETTABLE = ['calendars', 'workspaces', 'pinned', 'first_run_done'];

function state() {
  S.now = Math.floor((Date.now() - lag) / 1000);
  S.lumibar.uptime_secs = 273600 + Math.floor((Date.now() - started) / 1000);
  if (S.focus.running) {
    S.focus.left_secs = Math.max(0, Math.round((S.focus._end - Date.now()) / 1000));
    if (!S.focus.left_secs) { S.focus.running = false; S.focus.sessions_today++; }
  }
  const { _end, ...focus } = S.focus;
  return { ...S, focus };
}

function set(key, value) {
  const tw = /^tune:(.+)$/.exec(key), su = /^startup:(.+)$/.exec(key);
  if (tw || su) {
    const row = tw ? S.tune.tweaks.find((t) => t.id === tw[1]) : S.tune.startup.find((t) => t.id === su[1]);
    if (!row || typeof value !== 'boolean') return 'bad value';
    row[tw ? 'applied' : 'enabled'] = value;
    return null;
  }
  switch (key) {
    case 'preset':
      if (!S.presets.includes(value)) return 'unknown preset';
      S.settings.preset = value;
      S.theme = { dark: !['Apple Frost', 'Pure Light'].includes(value), accent: { 'Apple Frost': '#0A84FF', 'Fluent Pro': '#60CDFF', 'Pure Dark': '#E6E6EA', 'Pure Light': '#1C1C1E' }[value] || '#8AB4FF' };
      return null;
    case 'accent':
      if (value !== 'system' && !/^#[0-9A-Fa-f]{6}$/.test(value)) return 'bad accent';
      S.settings.accent = value;
      return null;
    case 'corners':
      if (!Array.isArray(value) || value.length !== 4 || !value.every((v) => S.corner_actions.includes(v))) return 'bad corners';
      S.corners = value;
      return null;
    case 'snippets':
      if (!Array.isArray(value)) return 'bad snippets';
      S.snippets = value.map(({ code, text }) => ({ code: String(code), text: String(text) }));
      return null;
    case 'ignored_apps':
      if (!Array.isArray(value)) return 'bad list';
      S.ignored_apps = value.map(String);
      return null;
  }
  if (NOT_SETTABLE.includes(key) || !(key in S.settings)) return `unknown key ${key}`;
  const cur = S.settings[key];
  if (typeof cur !== typeof value) return `wrong type for ${key}`;
  if (key === 'reminder_minutes' && ![5, 10, 15, 30].includes(value)) return 'bad reminder';
  if (RANGES[key]) value = Math.min(RANGES[key][1], Math.max(RANGES[key][0], value));
  S.settings[key] = value;
  if (key === 'claude_ask') S.settings.claude_pause_media = value === 'pause';
  return null;
}

function act(name, args = {}) {
  switch (name) {
    case 'wifi_sign_in': Object.assign(S.wifi, { online: true, portal: false, ping_ms: 42 }); return {};
    case 'wifi_forget': S.wifi.saved_signin = false; return {};
    case 'clean_up': S.disk.free_gb = +(S.disk.free_gb + S.disk.junk_gb).toFixed(1); S.disk.junk_gb = 0; return {};
    case 'close_app': S.heavy = S.heavy.filter((h) => h.name !== args.name); return {};
    case 'ignore_app': if (!S.ignored_apps.includes(args.name)) S.ignored_apps.push(args.name); S.heavy = S.heavy.filter((h) => h.name !== args.name); return {};
    case 'unignore_app': S.ignored_apps = S.ignored_apps.filter((n) => n !== args.name); return {};
    case 'calendar_paste_link': return { result: 'No calendar link on the clipboard.' };
    case 'calendar_remove': S.settings.calendars = S.settings.calendars.filter((c) => c.index !== args.index); return {};
    case 'tune_cleanse': S.tune.tweaks.forEach((t) => { if (t.group !== 'admin' && t.id !== 'background_apps') t.applied = true; }); return {};
    case 'tune_restore': S.tune.tweaks.forEach((t) => { t.applied = false; }); return {};
    case 'tune_admin_all': S.tune.tweaks.forEach((t) => { if (t.group === 'admin') t.applied = true; }); return {};
    case 'focus_start': S.focus.running = true; S.focus._end = Date.now() + (Number(args.minutes) || 25) * 60000; return {};
    case 'focus_stop': S.focus.running = false; S.focus.left_secs = 0; return {};
    case 'quick_add': S.calendar.events.push({ title: args.text, start: S.now + 7200, end: S.now + 10800, all_day: false, id: 9, task: false, done: false, location: '', link: '' }); return {};
    case 'task_done': { const t = S.calendar.events.find((e) => e.id === args.id); if (t) t.done = !t.done; return {}; }
    case 'open_file': case 'screentime_open': case 'workspaces_open': return {};
    case 'bluetooth_set': S.bluetooth.on = args.on; return {};
    case 'claude_open': case 'claude_new': case 'calendar_connect_google': case 'restart_explorer':
    case 'restart_lumibar': case 'quit_lumibar': case 'open_old_settings': return {};
    case 'open_url': return /^(https:|ms-settings:)/.test(args.url || '') ? {} : { error: 'only https: or ms-settings:' };
  }
  return { error: `unknown action ${name}` };
}

function send(res, code, body, type = 'application/json') {
  res.writeHead(code, { 'Content-Type': type, 'Cache-Control': 'no-store' });
  res.end(typeof body === 'string' ? body : JSON.stringify(body));
}

http.createServer((req, res) => {
  const url = new URL(req.url, `http://${req.headers.host}`);
  if (url.searchParams.get('t') !== TOKEN) return send(res, 403, 'forbidden', 'text/plain');
  if (req.method === 'GET' && url.pathname === '/board') return send(res, 200, fs.readFileSync(path.join(ROOT, 'index.html'), 'utf8'), 'text/html; charset=utf-8');
  if (req.method === 'GET' && url.pathname === '/api/state') return send(res, 200, state());
  if (req.method !== 'POST' || !['/api/set', '/api/act'].includes(url.pathname)) return send(res, 404, 'not found', 'text/plain');
  let body = '';
  req.on('data', (c) => { body += c; });
  req.on('end', () => {
    let j;
    try { j = JSON.parse(body); } catch { return send(res, 400, { ok: false, error: 'bad json' }); }
    console.log(url.pathname, body);
    if (url.pathname === '/api/set') {
      const error = set(j.key, j.value);
      return send(res, 200, error ? { ok: false, error, state: state() } : { ok: true, state: state() });
    }
    if (req.headers['x-dry-run'] === '1') return send(res, 200, { ok: true, dry_run: true, would: `${j.args?.text} · Tomorrow 1:00 PM` });
    const r = act(j.name, j.args);
    return send(res, 200, r.error ? { ok: false, error: r.error, state: state() } : { ok: true, result: r.result, state: state() });
  });
}).listen(PORT, '127.0.0.1', () => console.log(`board dev: http://127.0.0.1:${PORT}/board?t=${TOKEN}`));
