// Runs in LumiBar's own WhatsApp Web (web.whatsapp.com) before the page's scripts.
// - Notifications: WhatsApp's are handed to LumiBar (the island shows them), not shown here.
// - State: linked (the chat list is up) or not (the QR code), and the unread count.
// - Open a chat by its name and put the cursor in the message box (Reply in the island), and say
//   when it's there (LumiBar then pastes files you chose to send: you press Send).
// - List the recent chats (Send to WhatsApp's chat picker).
// Read-only otherwise: it never sends anything by itself.
(() => {
  if (location.host !== 'web.whatsapp.com') return;
  const post = m => { try { chrome.webview.postMessage(JSON.stringify(m)); } catch (e) {} };
  // Profile photos: as image data when the page can read them, else WhatsApp's photo address.
  const toData = src => new Promise(res => {
    if (!src) return res(null);
    if (src.startsWith('data:image/')) return res(src);
    fetch(src).then(r => r.blob()).then(b => { if (!/^image\//.test(b.type)) return res(null); const fr = new FileReader(); fr.onload = () => res(fr.result); fr.onerror = () => res(null); fr.readAsDataURL(b); }).catch(() => res(null));
  });
  const avatar = (chat, src) => {
    if (!chat || typeof src !== 'string' || !src) return;
    toData(src).then(d => {
      if (d) post({ cmd: 'avatar', chat, data: d });
      else if (/^https:\/\/[a-z0-9.-]*\.whatsapp\.net\//.test(src)) post({ cmd: 'avatar', chat, url: src });
    });
  };
  let lastMsgAt = 0;
  const msg = (title, o) => { o = o || {}; lastMsgAt = Date.now(); post({ cmd: 'msg', chat: String(title || ''), text: String(o.body || ''), tag: String(o.tag || '') }); avatar(String(title || ''), o.icon); };

  // WhatsApp shows a notification only once it has permission: it has it, and LumiBar shows them.
  class LumiNotification extends EventTarget {
    constructor(title, o) { super(); msg(title, o); this.onclick = null; this.onclose = null; }
    close() {}
    static get permission() { return 'granted'; }
    static requestPermission(cb) { if (typeof cb === 'function') cb('granted'); return Promise.resolve('granted'); }
  }
  try { Object.defineProperty(window, 'Notification', { value: LumiNotification, configurable: true, writable: true }); } catch (e) {}
  if (window.ServiceWorkerRegistration) ServiceWorkerRegistration.prototype.showNotification = function (t, o) { msg(t, o); return Promise.resolve(); };

  // Linked (chat list showing) and unread ("(3) WhatsApp"), sent when they change. When the
  // unread count goes up and WhatsApp raised no notification (it doesn't always, e.g. while
  // another device is active), the chats marked unread in the list say who wrote and what.
  let last = '', lastUnread = 0;
  setInterval(() => {
    const linked = !!document.querySelector('#pane-side');
    const m = /^\((\d+)\)/.exec(document.title);
    const unread = m ? +m[1] : 0;
    // (A notification just before this check, or just after, covers it.)
    if (unread > lastUnread) { const seen = Date.now(); setTimeout(() => { if (lastMsgAt < seen - 2500) unreadChats().forEach(c => post({ cmd: 'msg', chat: c.chat, text: c.text, from: 'list' })); }, 1200); }
    lastUnread = unread;
    const s = JSON.stringify({ cmd: 'state', linked, unread });
    if (s !== last) { last = s; post(JSON.parse(s)); }
  }, 2000);
  // Rows with an unread badge: the chat's name and its last message (the row's next titled span).
  const unreadChats = () => [...document.querySelectorAll('#pane-side [role="listitem"], #pane-side [role="row"]')]
    .filter(r => r.querySelector('[aria-label*="unread" i]'))
    .slice(0, 5)
    .map(r => { const t = [...r.querySelectorAll('span[title]')].map(s => s.getAttribute('title')); return { chat: t[0] || '', text: t[1] || '' }; })
    .filter(c => c.chat);

  // Open a chat by its name: its row in the chat list if it's there, else search for it.
  const click = el => ['mousedown', 'mouseup', 'click'].forEach(t => el.dispatchEvent(new MouseEvent(t, { bubbles: true, cancelable: true, view: window })));
  const composer = () => document.querySelector('footer div[contenteditable="true"]');
  function focusComposer(tries, done) {
    const box = composer();
    if (box) { box.focus(); if (done) done(); return; }
    if (tries > 0) setTimeout(() => focusComposer(tries - 1, done), 150);
  }
  // Each chat row's name: the row's first titled span (later ones are message previews).
  const ROW = '[role="listitem"], [role="row"]';
  const chatNames = () => [...document.querySelectorAll('#pane-side ' + ROW)].map(r => r.querySelector('span[title]')).filter(Boolean);
  const rowOf = s => s.closest(ROW + ', [tabindex]') || s;
  function openChat(name, done) {
    const rows = chatNames();
    const hit = rows.find(s => s.getAttribute('title') === name) || rows.find(s => (s.getAttribute('title') || '').startsWith(name));
    if (hit) { click(rowOf(hit)); focusComposer(12, done); return; }
    // Not in the visible list: type it into the search box and take the first result.
    const search = document.querySelector('#side div[contenteditable="true"]');
    if (!search) return;
    search.focus();
    document.execCommand('selectAll', false);
    document.execCommand('insertText', false, name);
    setTimeout(() => { const first = chatNames()[0]; if (first) { click(rowOf(first)); focusComposer(12, done); } }, 700);
  }
  // The chat list's photos, each sent once (again when it changes).
  const sentPics = {};
  const listPhotos = () => document.querySelectorAll('#pane-side ' + ROW).forEach(r => {
    const name = r.querySelector('span[title]'), img = r.querySelector('img[src]');
    if (!name || !img) return;
    const chat = name.getAttribute('title'), src = img.getAttribute('src');
    if (chat && src && sentPics[chat] !== src) { sentPics[chat] = src; avatar(chat, src); }
  });
  setInterval(listPhotos, 20000);
  window.chrome && chrome.webview && chrome.webview.addEventListener('message', e => {
    const m = typeof e.data === 'string' ? JSON.parse(e.data) : e.data;
    if (!m) return;
    // `paste`: files to send are on the clipboard; say when the message box is ready for them.
    const ready = m.paste ? () => post({ cmd: 'composer' }) : null;
    if (m.cmd === 'open' && m.chat) openChat(m.chat, ready);
    if (m.cmd === 'focus') focusComposer(4, ready);
    if (m.cmd === 'photos') listPhotos();
    if (m.cmd === 'chats') post({ cmd: 'chats', names: [...new Set(chatNames().map(s => s.getAttribute('title')).filter(Boolean))].slice(0, 8) });
  });
})();
