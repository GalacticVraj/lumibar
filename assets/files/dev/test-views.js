// Gallery, Columns and remembered views, with sample data. Load with make-loader.js first.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S), J = (...p) => [U, ...p].join(S);
  const go = async p => { await page.evaluate(x => window.__lumi.go(x), p); await page.waitForTimeout(300); };
  const view = () => page.evaluate(() => window.__lumi.cur().view);
  const loc = () => page.evaluate(() => window.__lumi.cur().loc);
  const sel = () => page.evaluate(() => [...window.__lumi.cur().sel]);
  await page.evaluate(() => { try { localStorage.removeItem('lumi-views'); } catch (e) {} });

  // A photo folder opens as a Gallery of big previews
  await go(J('Pictures', 'Camera Roll'));
  ok(await view() === 'gallery', `a photo folder opens in Gallery (${await view()})`);
  const g = await page.locator('#main .gal[data-id]').first().boundingBox();
  ok(g && g.width >= 160 && Math.abs(g.width - g.height) < 4, `gallery tiles are big squares (${g && Math.round(g.width)}×${g && Math.round(g.height)})`);
  const m = await page.locator('#main').boundingBox(), row = await page.$$eval('#main .gal[data-id]', t => t.filter(x => Math.abs(x.getBoundingClientRect().top - t[0].getBoundingClientRect().top) < 2).map(x => x.getBoundingClientRect().right));
  ok(Math.max(...row) > m.x + m.width - 40, 'a gallery row fills the width');
  await page.locator('#main .gal[data-id]').nth(1).click();
  ok((await sel()).length === 1, 'clicking a gallery tile selects it');

  // Views are remembered per folder; ordinary folders open in Details
  await go(J('Documents'));
  ok(await view() === 'details', 'a documents folder opens in Details');
  await page.locator('[data-view="grid"]').click(); await page.waitForTimeout(150);
  await go(J('Music')); await go(J('Documents'));
  ok(await view() === 'grid', 'Documents keeps the Grid you chose');
  await page.keyboard.press('Control+1'); await page.waitForTimeout(150);
  ok(await view() === 'details', 'Ctrl+1 is Details');

  // Columns: the path as columns; a folder opens to the right; a file shows its preview
  await go(J('Documents', 'College'));
  await page.keyboard.press('Control+4'); await page.waitForTimeout(250);
  ok(await view() === 'columns', 'Ctrl+4 is Columns');
  const cols = () => page.$$eval('#main .col', c => c.map(x => x.dataset.path));
  ok(JSON.stringify(await cols()) === JSON.stringify([J('Documents'), J('Documents', 'College')]), `columns from the place to here (${await cols()})`);
  ok(await page.locator('#main .col').first().locator('.ci.path .nm', { hasText: 'College' }).count() === 1, 'the folder on the path is marked in its column');
  await page.locator('#main .col').nth(1).locator('.ci .nm', { hasText: 'Semester 5' }).click(); await page.waitForTimeout(300);
  ok(await loc() === J('Documents', 'College', 'Semester 5') && (await cols()).length === 3, 'clicking a folder opens it in a new column');
  await page.locator('#main .col').nth(2).locator('.ci .nm', { hasText: 'OS_unit3_notes.pdf' }).click(); await page.waitForTimeout(200);
  ok((await sel()).length === 1, 'clicking a file selects it');
  ok((await page.locator('#main .colpv').innerText()).includes('OS_unit3_notes.pdf'), 'and the last column previews it');
  await page.keyboard.press('ArrowLeft'); await page.waitForTimeout(300);
  ok(await loc() === J('Documents', 'College'), 'Left goes back a column');
  ok((await sel())[0] === J('Documents', 'College', 'Semester 5'), 'with the folder you came from selected');
  await page.keyboard.press('ArrowRight'); await page.waitForTimeout(300);
  ok(await loc() === J('Documents', 'College', 'Semester 5'), 'Right opens the selected folder');
  await page.locator('#main .col').first().locator('.ci .nm', { hasText: 'Taxes' }).click(); await page.waitForTimeout(300);
  ok(await loc() === J('Documents', 'Taxes') && (await cols()).length === 2, 'a folder in an earlier column replaces the columns after it');
  await page.keyboard.press('Control+1');
  await page.evaluate(() => { try { localStorage.removeItem('lumi-views'); } catch (e) {} });

  if (fails.length) throw new Error(fails.join(' | '));
  return 'views: all passed';
}
