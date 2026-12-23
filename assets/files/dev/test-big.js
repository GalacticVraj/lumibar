// A 10,000-file folder stays fast and light. Load with: make-loader.js <out> 10000
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  await page.evaluate(() => { try { localStorage.removeItem('lumi-views'); } catch (e) {} });
  const B = ['C:', 'Users', 'you', 'Big'].join(String.fromCharCode(92));
  await page.evaluate(p => window.__lumi.go(p), B);
  await page.waitForTimeout(600);
  const ms = await page.evaluate(() => window.__lumi.lastOpenMs());
  ok(ms != null && ms <= 300, `first items within 300 ms (was ${ms})`);
  const dom = await page.locator('#main [data-id]').count();
  ok(dom > 0 && dom < 600, `only visible rows are in the page (${dom})`);
  await page.evaluate(() => { const m = document.querySelector('#main'); m.scrollTop = m.scrollHeight; });
  await page.waitForTimeout(300);
  ok((await page.$$eval('#main [data-id] .nm', n => n.map(x => x.textContent))).includes('file_09999.mp3'), 'scrolling to the end shows the last file');
  await page.locator('[data-view="grid"]').click(); await page.waitForTimeout(300);
  const tiles = await page.locator('#main .tile[data-id]').count();
  ok(tiles > 0 && tiles < 600, `grid also draws only what is visible (${tiles})`);
  // Narrower window: the grid re-flows to fewer columns without spilling.
  await page.setViewportSize({ width: 900, height: 900 }); await page.waitForTimeout(400);
  const fit = await page.evaluate(() => { const m = document.querySelector('#main').getBoundingClientRect(); return [...document.querySelectorAll('#main .tile[data-id]')].every(t => t.getBoundingClientRect().right <= m.right + 1); });
  ok(fit, 'after a resize the grid fits the window');
  await page.setViewportSize({ width: 1440, height: 900 }); await page.waitForTimeout(300);
  await page.locator('[data-view="details"]').click();
  if (fails.length) throw new Error(fails.join(' | '));
  return 'big: all passed';
}
