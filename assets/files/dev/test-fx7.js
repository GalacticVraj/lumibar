// Ripple maximize, Quick Look, colour tags, place colours.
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

  // Colour tags: from the right-click menu; a dot on the file; a place in the sidebar
  await go(J('Desktop'));
  await page.locator('#main [data-id] .nm', { hasText: 'todo.txt' }).click({ button: 'right' }); await page.waitForTimeout(150);
  ok(await page.locator('#menu .tags [data-tag]').count() === 7, 'the menu offers six colours and none');
  await page.locator('#menu .tags [data-tag="red"]').click(); await page.waitForTimeout(200);
  const todo = page.locator('#main [data-id]', { hasText: 'todo.txt' });
  ok(await todo.locator('.tag').count() === 1, 'the file shows its colour');
  ok(await page.locator('#sidelist [data-loc="tag:red"]').count() === 1, 'Red appears in the sidebar');
  await page.locator('#sidelist [data-loc="tag:red"]').click(); await page.waitForTimeout(300);
  ok((await page.locator('#main [data-id]').allInnerTexts()).some(t => t.includes('todo')), 'Red lists the red files');
  ok(await page.evaluate(() => document.title.includes('Red') || document.querySelector('#crumbs').innerText.includes('Red')), 'the place is called Red');
  await page.locator('#main [data-id]', { hasText: 'todo' }).first().click({ button: 'right' }); await page.waitForTimeout(150);
  await page.locator('#menu .tags [data-tag=""]').click(); await page.waitForTimeout(250);
  ok(await page.locator('#sidelist [data-loc="tag:red"]').count() === 0, 'untagged: Red leaves the sidebar');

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
