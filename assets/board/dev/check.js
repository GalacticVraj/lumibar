// Mock-data check for the island dashboard page. Headless Edge only: nothing opens on screen.
//   node assets/board/dev/check.js [outDir] [hour, default 13: the add-here steps need an afternoon] [designs, default all]
// Starts dev/server.js, syntax-checks the page script, then drives one headless Edge over the
// DevTools protocol (events stay inside that offscreen page):
//  - the mock state renders with no JS error, no "undefined"/"NaN" text and nothing cut off;
//    with outDir, pictures of it land there;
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
const only = process.argv[4]?.split(','); // just these designs (so parts can run side by side)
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
  const send = (method, params = {}, ms = 15000) => Promise.race([
    new Promise((r) => { pending.set(++id, r); ws.send(JSON.stringify({ id, method, params })); }),
    sleep(ms).then(() => ({ error: { message: `${method} timed out` } })),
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
  return dt.ev(`return wait(() => document.readyState === 'complete' && S && /Your day/.test(document.getElementById('view').textContent));`);
}

(async () => {
  const html = fs.readFileSync(path.join(__dirname, '..', 'index.html'), 'utf8');
  const script = /<script>([\s\S]*?)<\/script>/.exec(html)[1];
  try { new vm.Script(script); report(true, 'script parses'); } catch (e) { report(false, 'script parses', e.message); }
  report(!/https?:\/\/(?!127\.0\.0\.1)/.test(html.replace(/<!--[\s\S]*?-->/g, '')), 'no network references');

  const server = spawn(process.execPath, [path.join(__dirname, 'server.js'), String(PORT), process.argv[3] || '13'], { stdio: ['ignore', 'pipe', 'inherit'] });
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
    const r = await dt.ev(`await new Promise((r) => setTimeout(r, 300)); const t = document.getElementById('view').innerText; return { err: document.getElementById('err').textContent, bad: (/.{0,40}\\b(undefined|NaN)\\b.{0,40}|\\[object Object\\]/.exec(t) || [''])[0], page: document.getElementById('app').scrollHeight <= 740, cards: document.querySelectorAll('section.card').length, clip: [...document.querySelectorAll('.card,header.sky,.focus,.set')].filter((e) => e.scrollHeight > e.clientHeight + 1 || e.scrollWidth > e.clientWidth + 1).map((e) => e.className + ' ' + e.scrollHeight + '/' + e.clientHeight).join(', ') };`);
    report(ready === true && r && !r.err && !r.bad && r.cards === 5 && !r.clip && r.page, 'dashboard renders the mock state', ready !== true ? 'state did not render' : r?.err ? `js: ${r.err}` : r?.bad ? `text: ${r.bad}` : `cards: ${r?.cards}, cut off: ${r?.clip}, fits: ${r?.page}`);
    if (out) {
      const shot = await dt.send('Page.captureScreenshot', { format: 'png' });
      if (shot.result) fs.writeFileSync(path.resolve(out, 'dashboard.png'), Buffer.from(shot.result.data, 'base64'));
    }

    const api = () => fetch(`http://127.0.0.1:${PORT}/api/state?t=dev`).then((x) => x.json());
    const step = async (name, body, ok) => { const got = await dt.ev(body); report(await ok(got), `interact: ${name}`, `page said ${JSON.stringify(got)}`); };
    const btn = (text) => `[...document.querySelectorAll('button')].find((x) => x.textContent.trim() === '${text}')`;
    const shoot = async (name, w = 1100, h = 740) => {
      if (!out) return;
      const other = w !== 1100 || h !== 740; // setting the same size again can stall the next picture
      if (other) await dt.send('Emulation.setDeviceMetricsOverride', { width: w, height: h, deviceScaleFactor: 1, mobile: false });
      await sleep(250);
      // Headless Edge sometimes never answers for a page that isn't changing: change it and ask again.
      let s = {};
      for (let k = 0; k < 4 && !s.result; k++) {
        await dt.ev(`document.body.style.opacity = ${k % 2 ? 1 : 0.999}; return 1;`);
        s = await dt.send('Page.captureScreenshot', { format: 'png' }, 2500);
      }
      if (!s.result) report(false, `picture ${name}`, s.error?.message);
      else fs.writeFileSync(path.resolve(out, `${name}.png`), Buffer.from(s.result.data, 'base64'));
      if (other) await dt.send('Emulation.setDeviceMetricsOverride', { width: 1100, height: 740, deviceScaleFactor: 1, mobile: false });
    };
    await shoot('small', 1093, 590); // 1366x768 at 125%
    await shoot('narrow', 860, 600);
    await step('small screens scroll instead of cutting off', `const a = document.getElementById('app'); return getComputedStyle(a).overflowY;`, async (x) => x === 'auto');
    const at = (sel, frac, type) => `{ const r = document.querySelector('${sel}').getBoundingClientRect(); document.querySelector('${sel}').dispatchEvent(new MouseEvent('${type}', { bubbles: true, clientX: r.left + r.width * ${frac}, clientY: r.top + 20 })); }`;
    await step('sky: a free time offers to add there', `${at('.hit', 0.8, 'mousemove')} ${at('.hit', 0.8, 'click')} const i = document.getElementById('add'); return [document.querySelector('.ghost').textContent, i.value, document.activeElement === i];`, async (x) => x?.[0] === 'Add at 7:00 PM' && x[1] === ' at 7:00pm' && x[2] === true);
    await step('sky: a time already past does not', `${at('.hit', 0.2, 'mousemove')} return document.querySelector('.ghost') === null;`, async (x) => x === true);
    await step('add box shows what it understood', `const i = document.getElementById('add'); i.value = 'lunch'; i.dispatchEvent(new Event('input', { bubbles: true })); return wait(() => /lunch . Tomorrow/.test(document.querySelector('.read').textContent));`, async (x) => x === true);
    await step('add box adds and clears', `const i = document.getElementById('add'); i.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })); await wait(() => i.value === ''); return i.value;`, async (x) => x === '' && (await api()).calendar.events.some((e) => e.title === 'lunch'));
    await step('typing survives the 1 s refresh', `const i = document.getElementById('add'); i.value = 'keep me'; i.dispatchEvent(new Event('input', { bubbles: true })); await new Promise((r) => setTimeout(r, 1300)); const v = document.getElementById('add').value; i.value = ''; i.dispatchEvent(new Event('input', { bubbles: true })); return v;`, async (x) => x === 'keep me');
    await step('a task ticks', `document.querySelector('[aria-label="Pay hostel fees"]').click(); return wait(() => document.querySelector('[aria-label="Pay hostel fees"]').getAttribute('aria-checked') === 'true');`, async (x) => x === true && (await api()).calendar.events.find((e) => e.id === 3).done === true);
    await step('focus: the card sets the length', `const l = document.getElementById('len'); l.value = 45; l.dispatchEvent(new Event('input', { bubbles: true })); return document.querySelector('.mins').textContent;`, async (x) => x === '45min');
    await step('focus: Start runs it', `${btn('Start')}.click(); return !!(await wait(() => ${btn('Stop')} && document.querySelector('.run')));`, async (x) => x === true && (await api()).focus.running === true);
    await shoot('focusing');
    await step('focus: Stop ends it', `${btn('Stop')}.click(); return !!(await wait(() => ${btn('Start')}));`, async (x) => x === true && (await api()).focus.running === false);
    await step('quiet saves', `[...document.querySelectorAll('[role=switch]')].find((x) => /Quiet/.test(x.textContent)).click(); await new Promise((r) => setTimeout(r, 400)); return 1;`, async () => (await api()).settings.quiet === true);
    await step('free up space', `${btn('Free up')}.click(); return wait(() => !document.body.textContent.includes('Free up') && !document.body.textContent.includes('Cleaning'));`, async () => (await api()).disk.junk_gb === 0);
    await step('theme switches to light', `document.querySelector('[aria-label="Apple Frost theme"]').click(); return wait(() => !document.documentElement.classList.contains('dark'));`, async (x) => x === true && (await api()).settings.preset === 'Apple Frost');
    await shoot('light');
    // Every design: opens from the Style panel, fits, and its own controls work.
    for (const id of (await dt.ev('return STYLES.map((s) => s[0])')).filter((x) => !only || only.includes(x))) {
      await step(`${id}: opens from the Style panel`, `document.querySelector('[aria-label="Style"]').click(); await wait(() => document.querySelector('.picks'), 1000); document.querySelectorAll('.pick')[STYLES.findIndex((s) => s[0] === '${id}')].click(); document.querySelector('.panel .btn').click(); await wait(() => style === '${id}'); return new Promise((r) => setTimeout(() => r(style), 300));`, async (x) => x === id && (await api()).settings.board_style === id);
      await step(`${id}: fits, nothing cut off`, `const v = document.getElementById('view'), bad = /.{0,30}\\b(undefined|NaN)\\b.{0,30}|\\[object Object\\]/.exec(v.innerText); const over = [...v.querySelectorAll('button,b,span,h1,h2')].filter((e) => !e.closest('.scr,.list,.run2,svg,.usage,.track') && e.textContent.trim() && getComputedStyle(e).display !== 'inline' && e.scrollWidth > e.clientWidth + 1 && !/ell|say/.test(e.className) && !e.querySelector('i,.over,.ell')).map((e) => e.className + ':' + e.textContent.slice(0, 20)); return { bad: bad && bad[0], tall: document.getElementById('app').scrollHeight, view: v.scrollHeight + '/' + v.clientHeight, over };`, async (x) => !x.bad && x.tall <= 740 && x.view.split('/')[0] - x.view.split('/')[1] <= 1 && !x.over.length);
      const was = (await api()).settings.quiet;
      await step(`${id}: Quiet flips`, `document.querySelector('[role=switch][aria-label=Quiet]').click(); await new Promise((r) => setTimeout(r, 300)); return document.querySelector('[role=switch][aria-label=Quiet]').getAttribute('aria-checked');`, async (x) => x === String(!was) && (await api()).settings.quiet === !was);
      if (id !== 'sky') await step(`${id}: focus length, start, stop`, `const l = document.getElementById('len'); l.value = 30; l.dispatchEvent(new Event('input', { bubbles: true })); document.querySelector('[aria-label="Start focus"]').click(); const ran = !!(await wait(() => document.querySelector('[aria-label="Stop focus"]'))); const mins = Math.round(S.focus.left_secs / 60); document.querySelector('[aria-label="Stop focus"]').click(); return [ran, mins, !!(await wait(() => document.querySelector('[aria-label="Start focus"]')))];`, async (x) => x[0] && x[1] === 30 && x[2]);
      await step(`${id}: add box and ticking`, `const i = document.getElementById('add'); i.value = 'call ${id}'; i.dispatchEvent(new Event('input', { bubbles: true })); i.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })); await wait(() => i.value === ''); const q = () => document.querySelector('[role=checkbox][aria-label="Pay hostel fees"]'), a = q().getAttribute('aria-checked'); q().click(); return wait(() => q().getAttribute('aria-checked') !== a);`, async (x) => x === true && JSON.stringify((await api()).calendar.events).includes(`call ${id}`));
      await shoot(`${id}-light`);
      await dt.ev(`await setKey('preset', 'Vision Glass'); return 1;`);
      await shoot(`${id}-dark`);
      await dt.ev(`await setKey('preset', 'Apple Frost'); return 1;`);
    }
    await step('Settings opens', `document.querySelector('[aria-label="Settings"]').click(); return 1;`, async () => true);
    await step('empty and null state render', `clearTimeout(pollT); const bad = []; for (const st of [{}, { settings: null, claude: null, battery: null, wifi: null, disk: null, heavy: null, focus: null, calendar: null, screentime: null, memory: null, cpu: null, bluetooth: null, buds: null }]) { S = st; render(); await new Promise((r) => setTimeout(r, 30)); const x = /.{0,30}\\b(undefined|NaN)\\b.{0,30}|\\[object Object\\]/.exec(document.getElementById('view').innerText); if (x) bad.push(x[0]); } poll(); return bad.join(' | ') || document.getElementById('err').textContent;`, (e) => e === '');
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
