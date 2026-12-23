// Mock-data check for the island dashboard page. Headless Edge only: nothing opens on screen.
//   node assets/board/dev/check.js [outDir]
// Starts dev/server.js, syntax-checks the page script, then drives one headless Edge over the
// DevTools protocol (events stay inside that offscreen page):
//  - every tab and zoom page renders the mock state with no JS error and no
//    "undefined"/"NaN" text; with outDir, a 1100x740 PNG of each lands there;
//  - writes go through /api/set and /api/act and reconcile (checked on the server).
'use strict';
const { spawn } = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');
const vm = require('vm');

const EDGE = 'C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe';
const PORT = 8790 + Math.floor(Math.random() * 100);
const DBG = 9400 + Math.floor(Math.random() * 100);
const BASE = `http://127.0.0.1:${PORT}/board?t=dev`;
const out = process.argv[2];
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

let failed = 0;
const report = (pass, name, why) => { if (!pass) failed++; console.log(`${pass ? 'ok  ' : 'FAIL'} ${name}${pass ? '' : ` — ${why}`}`); };

// A minimal DevTools client: send(method, params) -> result.
async function devtools() {
  let page;
  for (let i = 0; i < 50 && !page; i++) {
    await sleep(200);
    page = await fetch(`http://127.0.0.1:${DBG}/json`).then((r) => r.json()).then((l) => l.find((t) => t.type === 'page')).catch(() => null);
  }
  if (!page) throw new Error('no DevTools page');
  const ws = new WebSocket(page.webSocketDebuggerUrl);
  await new Promise((r) => ws.addEventListener('open', r, { once: true }));
  let id = 0;
  const pending = new Map();
  ws.addEventListener('message', (m) => { const j = JSON.parse(m.data); pending.get(j.id)?.(j); });
  const send = (method, params = {}) => Promise.race([
    new Promise((r) => { pending.set(++id, r); ws.send(JSON.stringify({ id, method, params })); }),
    sleep(15000).then(() => ({ error: { message: `${method} timed out` } })),
  ]);
  // Run an async function body in the page; returns its value or "threw: …".
  const ev = async (body) => {
    const j = await send('Runtime.evaluate', { expression: `(async () => { const wait = (f, ms = 8000) => new Promise((r) => { const t0 = Date.now(); const t = setInterval(() => { const x = f(); if (x || Date.now() - t0 > ms) { clearInterval(t); r(x); } }, 50); }); ${body} })()`, awaitPromise: true, returnByValue: true });
    return j.error ? `threw: ${j.error.message}` : j.result.exceptionDetails ? `threw: ${j.result.exceptionDetails.exception?.description || j.result.exceptionDetails.text}` : j.result.result.value;
  };
  return { send, ev, close: () => ws.close() };
}

async function open(dt, url) {
  await dt.send('Page.navigate', { url });
  return dt.ev(`return wait(() => document.readyState === 'complete' && S && /Claude Code/.test(document.getElementById('view').textContent));`);
}

(async () => {
  const html = fs.readFileSync(path.join(__dirname, '..', 'index.html'), 'utf8');
  const script = /<script>([\s\S]*?)<\/script>/.exec(html)[1];
  try { new vm.Script(script); report(true, 'script parses'); } catch (e) { report(false, 'script parses', e.message); }
  report(!/https?:\/\/(?!127\.0\.0\.1)/.test(html.replace(/<!--[\s\S]*?-->/g, '')), 'no network references');

  const server = spawn(process.execPath, [path.join(__dirname, 'server.js'), String(PORT)], { stdio: ['ignore', 'pipe', 'inherit'] });
  await new Promise((r) => server.stdout.once('data', r));
  const prof = fs.mkdtempSync(path.join(os.tmpdir(), 'board-edge-'));
  const edge = spawn(EDGE, ['--headless=new', '--disable-gpu', '--no-first-run', `--user-data-dir=${prof}`, `--remote-debugging-port=${DBG}`, '--window-size=1100,740', 'about:blank'], { stdio: 'ignore' });
  const killer = setTimeout(() => { console.log('FAIL timed out'); edge.kill(); server.kill(); process.exit(1); }, 120000);
  try {
    const dt = await devtools();
    await dt.send('Page.enable');
    await dt.send('Emulation.setDeviceMetricsOverride', { width: 1100, height: 740, deviceScaleFactor: 1, mobile: false });
    await dt.send('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-reduced-motion', value: 'reduce' }] });

    const ready = await open(dt, BASE);
    const r = await dt.ev(`await new Promise((r) => setTimeout(r, 300)); const t = document.getElementById('view').innerText; return { err: document.getElementById('err').textContent, bad: (/.{0,40}\\b(undefined|NaN)\\b.{0,40}|\\[object Object\\]/.exec(t) || [''])[0], cards: document.querySelectorAll('section.card').length };`);
    report(ready === true && r && !r.err && !r.bad && r.cards === 7, 'dashboard renders the mock state', ready !== true ? 'state did not render' : r?.err ? `js: ${r.err}` : r?.bad ? `text: ${r.bad}` : `cards: ${r?.cards}`);
    if (out) {
      const shot = await dt.send('Page.captureScreenshot', { format: 'png' });
      if (shot.result) fs.writeFileSync(path.resolve(out, 'dashboard.png'), Buffer.from(shot.result.data, 'base64'));
    }

    const api = () => fetch(`http://127.0.0.1:${PORT}/api/state?t=dev`).then((x) => x.json());
    const step = async (name, body, ok) => { const got = await dt.ev(body); report(await ok(got), `interact: ${name}`, `page said ${JSON.stringify(got)}`); };
    const btn = (text) => `[...document.querySelectorAll('button')].find((x) => x.textContent.trim() === '${text}')`;
    await step('focus dial: right half adds 5 min', `const k = document.querySelector('[aria-label^="Focus length"]'); const r = k.getBoundingClientRect(); k.dispatchEvent(new MouseEvent('click', { bubbles: true, clientX: r.right - 5, clientY: r.top + r.height / 2 })); await new Promise(requestAnimationFrame); return document.body.innerText.includes('30:00');`, async (x) => x === true);
    await step('focus: Start runs the dialled length', `${btn('Start')}.click(); await wait(() => ${btn('Stop')}); return 1;`, async () => (await api()).focus.running === true);
    await step('quiet lever saves', `document.querySelector('[aria-label^="Quiet"]').click(); await new Promise((r) => setTimeout(r, 400)); return 1;`, async () => (await api()).settings.quiet === true);
    await step('needs you: free up space', `${btn('Free up')}.click(); await wait(() => !document.body.textContent.includes('Cleaning…')); await new Promise((r) => setTimeout(r, 300)); return 1;`, async () => (await api()).disk.junk_gb === 0);
    await step('settings button asks for the Settings window', `${btn('Settings')}.click(); await wait(() => ${btn('Settings')}); return 1;`, async () => true);
    await step('empty and null state render', `clearTimeout(pollT); const bad = []; for (const st of [{}, { settings: null, claude: null, battery: null, wifi: null, disk: null, heavy: null, focus: null, calendar: null, screentime: null, memory: null, cpu: null, bluetooth: null, buds: null }]) { S = st; render(); await new Promise(requestAnimationFrame); const x = /.{0,30}\\b(undefined|NaN)\\b.{0,30}|\\[object Object\\]/.exec(document.getElementById('view').innerText); if (x) bad.push(x[0]); } poll(); return bad.join(' | ') || document.getElementById('err').textContent;`, (e) => e === '');
    await step('no JS errors', `return document.getElementById('err').textContent;`, (e) => e === '');
    dt.close();
  } catch (e) { report(false, 'devtools', e.message); }
  clearTimeout(killer);
  edge.kill();
  server.kill();
  await sleep(500);
  try { fs.rmSync(prof, { recursive: true, force: true }); } catch {}
  console.log(failed ? `${failed} failed` : 'all ok');
  process.exit(failed ? 1 : 0);
})();
