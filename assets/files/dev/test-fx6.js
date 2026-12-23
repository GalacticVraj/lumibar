// Maximize with light and a jump; This PC powers on; a fling lands with a ripple.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S), J = (...p) => [U, ...p].join(S);
  const running = sel => page.evaluate(s => [...document.querySelectorAll(s)].flatMap(el => el.getAnimations().filter(a => a.playState === 'running').map(a => a.animationName)), sel);

  // The window got maximized (by the button, a double-click, Snap or Win+Up)
  await page.evaluate(() => window.__lumi.onHost({ cmd: 'win', max: true })); await page.waitForTimeout(40);
  ok(await page.locator('#wmax').getAttribute('aria-label') === 'Restore', 'the button becomes Restore');
  ok((await page.locator('#wmax').innerText()).charCodeAt(0) === 0xE923, 'with the Restore glyph');
  const fx = await running('#fx, #fx *');
  ok(fx.some(n => n === 'wave'), `maximizing ripples (${fx})`);
  ok((await running('body')).length === 0 && await page.evaluate(() => getComputedStyle(document.body).transform) === 'none', 'the page itself isn\'t scaled (smooth while the window resizes)');
  await page.waitForTimeout(900);
  ok((await running('#fx, #fx *, body')).length === 0, 'then it is still');
  await page.evaluate(() => window.__lumi.onHost({ cmd: 'win', max: true })); await page.waitForTimeout(40);
  ok((await running('#fx, #fx *, body')).length === 0, 'the same state again does nothing');
  await page.evaluate(() => window.__lumi.onHost({ cmd: 'win', max: false })); await page.waitForTimeout(40);
  ok(await page.locator('#wmax').getAttribute('aria-label') === 'Maximize', 'restored: Maximize again');
  ok((await running('#fx, #fx *')).some(n => n === 'wavein'), 'restoring ripples back in');
  await page.waitForTimeout(700);

  // This PC: each drive rises in just after the one before
  await page.evaluate(() => window.__lumi.go('pc')); await page.waitForTimeout(60);
  const pc = await running('#main .card.dv');
  ok(pc.filter(n => /popin/.test(n)).length === 2, `each drive bounces in (${pc})`);
  const delays = await page.evaluate(() => [...document.querySelectorAll('#main .card.dv')].map(c => parseFloat(getComputedStyle(c).getPropertyValue('--t'))));
  ok(delays.length === 2 && delays[1] > delays[0], `one after another (${delays})`);
  await page.waitForTimeout(1500);

  // Scrolling keeps the rows still on screen (no rebuilding them, their icons, every row)
  await page.evaluate(p => window.__lumi.go(p), J('Big')); await page.waitForTimeout(400);
  await page.evaluate(() => { window.__keep = document.querySelectorAll('#list .row')[20]; window.__keepId = window.__keep.dataset.id; document.querySelector('#main').scrollTop += 96; });
  await page.waitForTimeout(120);
  ok(await page.evaluate(() => document.querySelector(`#list [data-id="${CSS.escape(window.__keepId)}"]`) === window.__keep), 'a row still on screen is the same row after scrolling');
  await page.evaluate(() => { document.querySelector('#main').scrollTop += 3200; }); await page.waitForTimeout(150);
  const vis = await page.evaluate(() => { const m = document.querySelector('#main').getBoundingClientRect(); const ys = [...document.querySelectorAll('#list .row')].map(r => r.getBoundingClientRect()); return [ys.some(b => b.top <= m.top + 40 && b.bottom >= m.top + 40), ys.some(b => b.top <= m.bottom - 10 && b.bottom >= m.bottom - 10), ys.length]; });
  ok(vis[0] && vis[1], `after a long jump the view is still full of rows (${vis})`);
  await page.evaluate(() => { document.querySelector('#main').scrollTop = 0; }); await page.waitForTimeout(150);

  // A fling lands with a ripple out from the middle
  await page.evaluate(p => window.__lumi.go(p), J('Big')); await page.waitForTimeout(400);
  const m = await page.locator('#main').boundingBox(); await page.mouse.move(m.x + 300, m.y + 200);
  for (let i = 0; i < 6; i++) { await page.mouse.wheel(0, 1200); await page.waitForTimeout(16); }
  await page.waitForTimeout(260);
  ok(await page.evaluate(() => document.querySelector('#list').classList.contains('land')), 'the fling lands');
  const ks = await page.evaluate(() => [...document.querySelectorAll('#list .row')].map(r => parseFloat(r.style.getPropertyValue('--k'))).filter(k => !isNaN(k)));
  ok(ks.length > 5 && Math.min(...ks) < 1 && Math.max(...ks) > 4, `rows ripple out from the middle (${ks.slice(0, 8)})`);
  await page.waitForTimeout(800);
  ok(!(await page.evaluate(() => document.querySelector('#list').classList.contains('land'))), 'and then it is still');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'fx6: all passed';
}
