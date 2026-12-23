// Real API, real disk. Run through make-live.js (it sets up the folder and the timed changes).
async (page, LIVE) => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const until = async (f, ms) => { const end = Date.now() + ms; while (Date.now() < end) { if (await f()) return true; await page.waitForTimeout(150); } return false; };
  const byName = re => page.locator('#main [data-id]').filter({ has: page.locator('.nm', { hasText: re }) }).first();
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto(LIVE.url + '&debug=1');
  await page.waitForFunction(() => window.__lumi, null, { timeout: 8000 });
  await page.evaluate(p => window.__lumi.go(p), LIVE.dir);
  ok(await until(async () => (await page.locator('#main [data-id]').count()) >= 5, 4000), 'the folder lists');

  await page.keyboard.press('Control+f'); await page.keyboard.type('needle');
  ok(await until(async () => (await page.locator('#main [data-id]').count()) === 3, 4000), 'search finds the 3 needles');
  await page.keyboard.press('Escape'); await page.waitForTimeout(300);

  await byName(/^a(\.txt)?$/).locator('.nm').click(); await page.keyboard.press('Space');
  ok(await until(async () => ((await page.locator('#pv pre').textContent().catch(() => '')) || '').includes('hello from the live test'), 3000), 'Space previews text');
  await page.keyboard.press('Escape'); await page.waitForTimeout(200);
  await byName(/^tone(\.wav)?$/).locator('.nm').click(); await page.keyboard.press('Space');
  ok(await until(() => page.evaluate(() => { const a = document.querySelector('#pv audio'); return !!a && a.readyState >= 1; }), 4000), 'Space previews audio');
  await page.keyboard.press('Escape'); await page.waitForTimeout(200);

  await page.keyboard.press('Alt+p'); await page.waitForTimeout(200);
  ok(await page.locator('#pane').isVisible(), 'Alt+P shows the details pane');
  await page.keyboard.press('Alt+p');
  ok(await until(async () => /MB/.test(await page.locator('#dbg').textContent().catch(() => '')), 4000), 'debug=1 shows memory');

  ok(await until(async () => (await page.locator('#main [data-id] .nm', { hasText: /^new(\.txt)?$/ }).count()) === 1, 12000), 'a new file appears by itself');
  ok(await until(() => page.evaluate(d => window.__lumi.cur().loc !== d, LIVE.dir), 12000), 'a deleted folder moves the view to its parent');
  ok((await page.locator('#toast').textContent()).includes('no longer exists'), 'and says why');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'live: all passed';
}
