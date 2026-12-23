// Selection and keyboard, like Explorer. Load with: make-loader.js <out> 10000
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  await page.evaluate(() => { try { localStorage.removeItem('lumi-views'); } catch (e) {} });
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S);
  const sel = () => page.evaluate(() => [...window.__lumi.cur().sel]);
  const focus = () => page.evaluate(() => window.__lumi.cur().focus);
  const rows = () => page.locator('#main [data-id]');
  const nm = p => p.split(S).pop();

  await page.evaluate(p => window.__lumi.go(p), [U, 'Pictures', 'Camera Roll'].join(S));
  await page.waitForTimeout(400);
  await page.locator('#status').click(); await page.keyboard.press('Control+1'); await page.waitForTimeout(200); // photo folders open in Gallery
  await rows().nth(2).click(); await rows().nth(7).click({ modifiers: ['Shift'] });
  ok((await sel()).length === 6, 'Shift-click selects the range (6)');
  await rows().nth(0).click({ modifiers: ['Control'] });
  ok((await sel()).length === 7, 'Ctrl-click adds one');
  await rows().nth(0).click({ modifiers: ['Control'] });
  ok((await sel()).length === 6, 'Ctrl-click again removes it');
  await page.keyboard.press('Escape');
  ok((await sel()).length === 0, 'Esc clears');

  // Box selection from the empty space below the rows, up across rows 2-4.
  const last = await rows().nth(8).boundingBox(), r2 = await rows().nth(2).boundingBox();
  await page.mouse.move(last.x + 300, last.y + last.height + 60); await page.mouse.down();
  await page.mouse.move(r2.x + 200, r2.y + 4, { steps: 8 }); await page.mouse.up();
  await page.waitForTimeout(100);
  const band = (await sel()).map(nm);
  ok(band.length === 7 && band.includes('IMG_3914.jpg') && !band.includes('IMG_3907.jpg'), `box selects the rows it touches (${band.join(',')})`);

  await page.keyboard.press('Control+a');
  ok((await sel()).length === 9, 'Ctrl+A selects all');
  await page.keyboard.press('Escape');

  // Type-ahead, Home, End.
  await page.evaluate(p => window.__lumi.go(p), [U, 'Documents'].join(S));
  await page.waitForTimeout(400);
  await page.locator('#status').click(); await page.keyboard.type('bu'); await page.waitForTimeout(100);
  ok(nm(await focus() || '') === 'Budget_2026.xlsx', 'typing jumps to the first match');
  await page.waitForTimeout(1200); await page.keyboard.type('i'); await page.waitForTimeout(100);
  ok(nm(await focus() || '') === 'ideas.md', 'after a pause typing starts over');
  const all = await page.evaluate(() => window.__lumi.order());
  await page.keyboard.press('End'); ok(await focus() === all[all.length - 1], 'End');
  await page.keyboard.press('Home'); ok(await focus() === all[0], 'Home');
  await page.keyboard.press('ArrowDown'); ok(await focus() === all[1], 'ArrowDown moves one row');

  // Big folder: the box auto-scrolls and selects rows that weren't drawn; End reaches the last.
  await page.evaluate(p => window.__lumi.go(p), [U, 'Big'].join(S));
  await page.waitForTimeout(500);
  const drawn = new Set(await page.$$eval('#main [data-id]', n => n.map(x => x.dataset.id)));
  const m = await page.locator('#main').boundingBox();
  const first = await rows().first().boundingBox();
  await page.mouse.move(m.x + m.width - 30, first.y + 4); await page.mouse.down();
  await page.mouse.move(m.x + m.width - 40, m.y + m.height - 4, { steps: 6 }); await page.waitForTimeout(1500); await page.mouse.up();
  const big = await sel();
  ok(big.some(id => !drawn.has(id)), `auto-scrolling box reaches undrawn rows (${big.length} selected)`);
  await page.keyboard.press('Escape');
  await page.keyboard.press('End'); await page.waitForTimeout(200);
  ok(nm(await focus() || '') === 'file_09999.mp3', 'End in a big folder');
  ok(await page.locator('#main [data-id].sel .nm', { hasText: 'file_09999.mp3' }).count() === 1, 'and shows it selected');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'select: all passed';
}
