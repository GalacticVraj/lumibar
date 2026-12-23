// Builds a playwright-cli run-code test of inject.js against a mock WhatsApp Web (served by the
// test itself: nothing reaches the real site). playwright-cli can't read files, so the script
// and the mock are embedded.
//   node assets/whatsapp/dev/make-test.js <out.js>
//   playwright-cli --raw run-code --filename=<out.js>
const fs = require('fs'), path = require('path');
const [out] = process.argv.slice(2);
const inject = fs.readFileSync(path.join(__dirname, '..', 'inject.js'), 'utf8');
// The parts of WhatsApp Web the script relies on: #side's search box, #pane-side's chat list
// (rows with span[title]), the footer's message box. Typing in search shows matching chats.
const mock = `<!doctype html><html><head><title>(3) WhatsApp</title></head><body>
<div id="side"><div id="search" contenteditable="true"></div></div>
<div id="pane-side">
  <div role="listitem" tabindex="-1"><img src="data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="><span title="Mom">Mom</span><span title="Dinner?">Dinner?</span></div>
  <div role="listitem" tabindex="-1"><span title="College group">College group</span><span title="Raj: exam moved">Raj: exam moved</span></div>
</div>
<footer><div id="composer" contenteditable="true"></div></footer>
<script>
  const ALL = ['Mom', 'College group', 'Raj Kumar'];
  const wire = () => document.querySelectorAll('#pane-side [role=listitem]').forEach(r => r.addEventListener('click', () => { window.__opened = r.querySelector('span[title]').title; }));
  wire();
  document.querySelector('#search').addEventListener('input', e => {
    const q = e.target.textContent.toLowerCase();
    document.querySelector('#pane-side').innerHTML = ALL.filter(n => n.toLowerCase().includes(q)).map(n => '<div role="listitem" tabindex="-1"><span title="' + n + '">' + n + '</span></div>').join('');
    wire();
  });
</script></body></html>`;
// LumiBar's side of chrome.webview: what the page posts, and a way to send it messages.
const host = `(() => {
  window.chrome = window.chrome || {}; const ls = []; window.__posted = [];
  chrome.webview = { postMessage: s => window.__posted.push(JSON.parse(s)), addEventListener: (t, f) => ls.push(f) };
  window.__host = m => ls.forEach(f => f({ data: m }));
})();`;
fs.writeFileSync(out, `async page0 => {
  // A fresh context each run: nothing (routes, scripts) carries over from an earlier run.
  const browser = page0.context().browser();
  const ctx = browser ? await browser.newContext() : page0.context();
  const page = await ctx.newPage();
  try { return await run(page); } finally { await page.close(); if (browser) await ctx.close(); }
  async function run(page) {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const MOCK = ${JSON.stringify(mock)};
  await ctx.route('https://web.whatsapp.com/**', r => r.fulfill({ status: 200, contentType: 'text/html', body: MOCK }));
  await ctx.route('https://example.com/**', r => r.fulfill({ status: 200, contentType: 'text/html', body: '<title>Example</title>' }));
  await page.addInitScript(${JSON.stringify(host)});
  await page.addInitScript(${JSON.stringify(inject)});
  await page.goto('https://web.whatsapp.com/');
  const posted = () => page.evaluate(() => window.__posted);

  // 1. Notifications go to LumiBar, with permission already granted
  ok(await page.evaluate(() => Notification.permission) === 'granted', 'WhatsApp sees notifications allowed');
  ok(await page.evaluate(() => Notification.requestPermission()) === 'granted', 'asking for permission says yes');
  await page.evaluate(() => { new Notification('Mom', { body: 'Dinner at 8?', tag: 't1' }); });
  ok((await posted()).some(m => m.cmd === 'msg' && m.chat === 'Mom' && m.text === 'Dinner at 8?'), 'a message reaches LumiBar: who and what');
  const n = await page.evaluate(() => { const x = new Notification('Raj', { body: 'hi' }); return typeof x.close === 'function' && typeof x.addEventListener === 'function'; });
  ok(n, 'the stand-in behaves like a notification (WhatsApp calls close, listens to it)');
  await page.evaluate(() => ServiceWorkerRegistration.prototype.showNotification.call({}, 'College group', { body: 'Raj: exam moved' }));
  ok((await posted()).some(m => m.cmd === 'msg' && m.chat === 'College group' && m.text === 'Raj: exam moved'), 'service-worker notifications too');
  await page.evaluate(() => { new Notification('', {}); });

  // 2. State: linked (chat list up) and unread from the title
  await page.waitForTimeout(2300);
  ok((await posted()).some(m => m.cmd === 'state' && m.linked === true && m.unread === 3), 'linked, 3 unread');
  await page.evaluate(() => { document.title = 'WhatsApp'; document.querySelector('#pane-side').id = 'gone'; });
  await page.waitForTimeout(2200);
  const st = (await posted()).filter(m => m.cmd === 'state');
  ok(st.length >= 2 && st[st.length - 1].linked === false && st[st.length - 1].unread === 0, 'not linked (QR showing), nothing unread');
  const before = st.length; await page.waitForTimeout(2200);
  ok((await posted()).filter(m => m.cmd === 'state').length === before, 'state is sent only when it changes');
  await page.evaluate(() => { document.querySelector('#gone').id = 'pane-side'; });

  // 3. Reply: open the chat, cursor in the message box
  await page.evaluate(() => window.__host({ cmd: 'open', chat: 'College group' }));
  await page.waitForTimeout(300);
  ok(await page.evaluate(() => window.__opened) === 'College group', 'Reply opens the right chat');
  ok(await page.evaluate(() => document.activeElement && document.activeElement.id) === 'composer', 'with the cursor in the message box');
  await page.evaluate(() => { document.activeElement.blur(); window.__opened = null; });
  await page.evaluate(() => window.__host(JSON.stringify({ cmd: 'open', chat: 'Raj Kumar' })));
  await page.waitForTimeout(1100);
  ok(await page.evaluate(() => window.__opened) === 'Raj Kumar', 'a chat not in the list is found through search');
  ok(await page.evaluate(() => document.activeElement && document.activeElement.id) === 'composer', 'and the cursor lands in its message box');
  ok(await page.evaluate(() => document.querySelector('#composer').textContent) === '', 'nothing is typed into the message (it never sends by itself)');
  await page.evaluate(() => { document.activeElement.blur(); });
  await page.evaluate(() => window.__host({ cmd: 'focus' }));
  await page.waitForTimeout(200);
  ok(await page.evaluate(() => document.activeElement && document.activeElement.id) === 'composer', 'Win+Shift+W puts the cursor in the box');

  // 5. Send to WhatsApp: the recent chats (names, not message previews), and "ready to paste"
  await page.goto('https://web.whatsapp.com/'); // a fresh chat list (section 3 searched)
  await page.evaluate(() => { window.__posted.length = 0; window.__host({ cmd: 'chats' }); });
  const chats = (await posted()).find(m => m.cmd === 'chats');
  ok(chats && JSON.stringify(chats.names) === JSON.stringify(['Mom', 'College group']), 'the chat picker lists chats, not message previews (' + JSON.stringify(chats && chats.names) + ')');
  await page.evaluate(() => { document.activeElement && document.activeElement.blur(); window.__posted.length = 0; window.__host({ cmd: 'open', chat: 'Mom', paste: true }); });
  await page.waitForTimeout(300);
  ok(await page.evaluate(() => window.__opened) === 'Mom', 'sending opens the chosen chat');
  ok((await posted()).some(m => m.cmd === 'composer'), 'and says when its message box is ready for the files');
  await page.evaluate(() => { window.__posted.length = 0; window.__host({ cmd: 'open', chat: 'College group' }); });
  await page.waitForTimeout(300);
  ok(!(await posted()).some(m => m.cmd === 'composer'), 'a plain Reply never asks for a paste');

  // 6. Profile photos: from a notification's icon, and from the chat list
  const PNG = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==';
  await page.evaluate(p => { window.__posted.length = 0; new Notification('Raj', { body: 'hi', icon: p }); }, PNG);
  await page.waitForTimeout(150);
  ok((await posted()).some(m => m.cmd === 'avatar' && m.chat === 'Raj' && m.data === PNG), "a notification's photo reaches LumiBar");
  await page.evaluate(() => { window.__posted.length = 0; new Notification('Ana', { body: 'hey', icon: 'https://pps.whatsapp.net/v/t61/123.jpg?oh=x' }); });
  await page.waitForTimeout(400);
  ok((await posted()).some(m => m.cmd === 'avatar' && m.chat === 'Ana' && m.url === 'https://pps.whatsapp.net/v/t61/123.jpg?oh=x'), "a photo the page can't read goes as WhatsApp's address");
  await page.evaluate(() => { window.__posted.length = 0; new Notification('Eve', { body: 'x', icon: 'https://evil.example/track.png' }); });
  await page.waitForTimeout(400);
  ok(!(await posted()).some(m => m.cmd === 'avatar'), 'never an address outside WhatsApp');
  await page.evaluate(() => { window.__posted.length = 0; window.__host({ cmd: 'photos' }); });
  await page.waitForTimeout(150);
  ok((await posted()).some(m => m.cmd === 'avatar' && m.chat === 'Mom' && m.data && m.data.startsWith('data:image/png')), "the chat list's photos too");
  await page.evaluate(() => { window.__posted.length = 0; window.__host({ cmd: 'photos' }); });
  await page.waitForTimeout(150);
  ok(!(await posted()).some(m => m.cmd === 'avatar'), 'each photo sent once');

  // 7. No notification from WhatsApp, but the unread count went up: the list says who and what
  await page.goto('https://web.whatsapp.com/');
  await page.waitForTimeout(2300); // the first state (3 unread) is the baseline
  await page.evaluate(() => {
    window.__posted.length = 0;
    const row = document.querySelector('#pane-side [role=listitem]');
    const badge = document.createElement('span'); badge.setAttribute('aria-label', '2 unread messages'); badge.textContent = '2'; row.append(badge);
    document.title = '(5) WhatsApp';
  });
  await page.waitForTimeout(3800);
  ok((await posted()).some(m => m.cmd === 'msg' && m.chat === 'Mom' && m.text === 'Dinner?' && m.from === 'list'), 'a message with no notification is still caught from the chat list');
  ok(!(await posted()).some(m => m.cmd === 'msg' && m.chat === 'College group'), 'only the chats marked unread');
  await page.evaluate(() => { window.__posted.length = 0; new Notification('Raj', { body: 'yo' }); document.title = '(6) WhatsApp'; });
  await page.waitForTimeout(3800);
  ok(!(await posted()).some(m => m.from === 'list'), 'when WhatsApp did notify, the list adds nothing');

  // 4. Anywhere else, the script stays out of the way
  await page.goto('https://example.com/');
  ok(await page.evaluate(() => Notification.name) !== 'LumiNotification', 'other sites keep their own notifications');
  ok(await page.evaluate(() => window.__posted.length) === 0, 'and nothing is sent to LumiBar');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'whatsapp inject: all passed';
  }
}`);
