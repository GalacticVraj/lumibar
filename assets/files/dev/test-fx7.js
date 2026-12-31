// Ripple maximize, Quick Look, pins, recents, place colours.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S), J = (...p) => [U, ...p].join(S);
  const go = async p => { await page.evaluate(x => window.__lumi.go(x), p); await page.waitForTimeout(300); };
  const running = sel => page.evaluate(s => [...document.querySelectorAll(s)].flatMap(el => el.getAnimations().filter(a => a.playState === 'running').map(a => a.animationName)), sel);

  // Maximize: one ring of light ripples out from the button; restoring, it ripples back in
  await page.evaluate(() => window.__lumi.onHost({ cmd: 'win', max: true })); await page.waitForTimeout(40);
  let fx = await running('#fx, #fx *');
  ok(fx.some(n => n === 'wave') && !fx.some(n => /burst|edge|sweep/.test(n)), `maximize ripples (${fx})`);
  await page.waitForTimeout(900);
  await page.evaluate(() => window.__lumi.onHost({ cmd: 'win', max: false })); await page.waitForTimeout(40);
  fx = await running('#fx, #fx *');
  ok(fx.some(n => n === 'wavein'), `restore ripples back in (${fx})`);
  await page.waitForTimeout(900);

  // Quick Look: zooms out of the file, blurs the window behind, counts, slides between files
  await go(J('Documents'));
  await page.locator('#main [data-id] .nm', { hasText: 'ideas.md' }).click(); await page.keyboard.press(' '); await page.waitForTimeout(60);
  ok(await page.locator('#pv.ql').count() === 1, 'Space opens Quick Look');
  ok((await running('#pv .box')).includes('qlin') && await page.evaluate(() => getComputedStyle(document.querySelector('#pv .box')).getPropertyValue('--fx')) !== '', 'it zooms out of the file');
  ok(/blur/.test(await page.evaluate(() => getComputedStyle(document.querySelector('#pv')).backdropFilter)), 'the window behind blurs');
  const c1 = await page.locator('#pv .count').innerText();
  ok(/^\d+ of \d+$/.test(c1), `it counts (${c1})`);
  await page.waitForTimeout(300);
  await page.keyboard.press('ArrowRight'); await page.waitForTimeout(40);
  ok((await running('#pv .box')).includes('qlnext') && await page.locator('#pv .count').innerText() !== c1, 'Right slides in the next file');
  await page.waitForTimeout(300);
  await page.keyboard.press(' '); await page.waitForTimeout(40);
  ok(await page.locator('#pv.closing').count() === 1, 'Space closes it, zooming back');
  await page.waitForTimeout(400);
  ok(await page.locator('#pv').count() === 0, 'and it is gone');

  // Pins: from the right-click menu to the sidebar, and back
  await go(J('Desktop'));
  await page.locator('#main [data-id] .nm', { hasText: 'todo.txt' }).click({ button: 'right' }); await page.waitForTimeout(150);
  await page.locator('#menu .mi', { hasText: 'Pin to sidebar' }).click(); await page.waitForTimeout(250);
  const pin = page.locator('#sidelist [data-pin]', { hasText: 'todo.txt' });
  ok(await pin.count() === 1, 'a pinned file is in the sidebar');
  await pin.click({ button: 'right' }); await page.waitForTimeout(150);
  await page.locator('#menu .mi', { hasText: 'Unpin from sidebar' }).click(); await page.waitForTimeout(250);
  ok(await pin.count() === 0, 'unpinned: it leaves');

  // Recent: a place in the sidebar, and first on Home with its kinds
  await page.locator('#sidelist [data-loc="recent"]').click(); await page.waitForTimeout(400);
  const names = await page.locator('#main [data-id]').allInnerTexts();
  ok(names.length === 5 && names[0].includes('Opened 5 min ago') && names[1].includes('Downloaded'), 'Recent lists what was opened and downloaded, the latest first: ' + names.slice(0, 2));
  await page.locator('#sidelist [data-loc="home"]').click(); await page.waitForTimeout(500);
  await page.locator('.rchip', { hasText: 'Opened' }).click(); await page.waitForTimeout(200);
  ok(await page.locator('#main .flat .row').count() === 1, 'Opened shows only opened files');
  await page.locator('.rchip', { hasText: 'Downloaded' }).click(); await page.waitForTimeout(200);
  ok(await page.locator('#main .flat .row').count() === 4, 'Downloaded shows only downloads');
  await page.locator('.rchip', { hasText: 'All' }).click();

  // A pin whose file has gone
  await go(J('Downloads'));
  await page.locator('#main [data-id] .nm', { hasText: 'setup' }).click({ button: 'right' }); await page.waitForTimeout(150);
  await page.locator('#menu .mi', { hasText: 'Pin to sidebar' }).click(); await page.waitForTimeout(250);
  await page.locator('#main [data-id] .nm', { hasText: 'setup' }).click(); await page.keyboard.press('Delete'); await page.waitForTimeout(900);
  await page.locator('#sidelist [data-pin]').click(); await page.waitForTimeout(400);
  ok(await page.locator('#sidelist [data-pin]').count() === 0 && (await page.locator('#toast').innerText()).includes('no longer pinned'), 'says so and leaves');

  // Place colours: the window takes the colour of the place you're in
  const place = async () => { await page.waitForTimeout(400); return page.evaluate(() => getComputedStyle(document.querySelector('#placeband')).backgroundColor); };
  await go(J('Pictures'));
  ok(await place() === 'rgb(236, 72, 153)', `Pictures is pink (${await place()})`);
  await go(J('Music'));
  ok(await place() === 'rgb(249, 115, 22)', `Music is orange (${await place()})`);
  await go(J('Documents', 'College'));
  ok(await place() === 'rgb(245, 158, 11)', `a folder in Documents takes Documents' colour (${await place()})`);

  if (fails.length) throw new Error(fails.join(' | '));
  return 'fx7: all passed';
}
