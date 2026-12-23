// Timeline (files by day along a river of days) and Photo wall (photos at their real proportions).
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S), J = (...p) => [U, ...p].join(S);
  const go = async p => { await page.evaluate(x => window.__lumi.go(x), p); await page.waitForTimeout(350); };
  const view = async v => { await page.locator(`#views [data-view="${v}"]`).click(); await page.waitForTimeout(450); };
  const laid = () => page.evaluate(() => [...document.querySelectorAll('#list [data-id]')].map(el => { const b = el.getBoundingClientRect(); return { id: el.dataset.id, x: b.left, y: b.top, w: b.width, h: b.height, r: b.right }; }).sort((a, b) => a.y - b.y || a.x - b.x));
  await page.setViewportSize({ width: 1200, height: 760 });

  // Timeline: newest first, grouped by day under day headings on a line of days
  await go(J('Downloads')); await view('timeline');
  ok(await page.locator('#list.tln').count() === 1, 'Timeline view');
  const heads = await page.locator('#list .dayh').allInnerTexts();
  ok(heads.length >= 2 && /^Today/.test(heads[0]), `day headings, today first (${heads.map(h => h.replace(/\n/g, ' '))})`);
  const t = await laid();
  const mods = await page.evaluate(ids => ids.map(id => window.__lumi.E.get(id).modified), t.map(x => x.id));
  ok(mods.every((m, i) => i === 0 || m <= mods[i - 1]), 'newest first');
  const h0 = await page.locator('#list .dayh').first().boundingBox();
  ok(h0.y < t[0].y, 'a day\'s heading sits above its files');

  // Large folders stay light: only what's near the screen is drawn
  await go(J('Big')); await view('timeline');
  ok(await page.locator('#list [data-id]').count() < 600, 'Big: a few hundred drawn, not ten thousand');
  await page.evaluate(() => { const m = document.querySelector('#main'); m.scrollTop = m.scrollHeight / 2; }); await page.waitForTimeout(250);
  const mid = await page.evaluate(() => { const m = document.querySelector('#main').getBoundingClientRect(); return [...document.querySelectorAll('#list [data-id]')].some(el => { const b = el.getBoundingClientRect(); return b.top > m.top && b.bottom < m.bottom; }); });
  ok(mid, 'files are on screen halfway down');
  const pin = await page.evaluate(() => { const p = document.querySelector('#daypin .dayh'); return p && !p.hidden ? p.innerText : ''; });
  ok(/\S/.test(pin), `the day you're in stays pinned at the top (${pin.replace(/\n/g, ' ')})`);
  await page.evaluate(() => { document.querySelector('#main').scrollTop = 0; }); await page.waitForTimeout(200);
  ok(await page.evaluate(() => { const p = document.querySelector('#daypin .dayh'); return !p || p.hidden; }), 'at the top, its own heading shows instead');

  // Photo wall: real proportions, rows filled edge to edge
  await go(J('Pictures', 'Camera Roll')); await view('wall');
  ok(await page.locator('#list.wall').count() === 1, 'Photo wall view');
  const w = await laid();
  ok(new Set(w.map(x => Math.round(x.w))).size > 1, `photos keep their shapes (${[...new Set(w.map(x => Math.round(x.w)))]})`);
  const ratios = await page.evaluate(ids => ids.map(id => window.__lumi.E.get(id).ratio || 0), w.map(x => x.id));
  ok(w.every((x, i) => !ratios[i] || Math.abs(x.w / x.h - ratios[i]) < .04), 'each at its real proportions');
  const rows = {}; w.forEach(x => { (rows[Math.round(x.y)] = rows[Math.round(x.y)] || []).push(x); });
  const full = Object.values(rows).slice(0, -1).map(r => Math.round(Math.max(...r.map(x => x.r))));
  ok(full.length >= 1 && full.every(r => Math.abs(r - full[0]) <= 2), `full rows end at the same edge (${full})`);

  // Remembered per folder, like the other views
  await go(J('Downloads')); await go(J('Pictures', 'Camera Roll'));
  ok(await page.locator('#list.wall').count() === 1, 'the folder remembers Photo wall');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'fx8: all passed';
}
