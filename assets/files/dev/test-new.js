// Chips, tabs, Ctrl+K and the Recycle Bin, with sample data. Load with make-loader.js first.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  await page.evaluate(() => { try { localStorage.removeItem('lumi-views'); } catch (e) {} });
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S), J = (...p) => [U, ...p].join(S);
  const names = () => page.$$eval('#main [data-id] .nm', n => n.map(x => x.textContent));
  const go = async p => { await page.evaluate(x => window.__lumi.go(x), p); await page.waitForTimeout(250); };
  const loc = () => page.evaluate(() => window.__lumi.cur().loc);
  const tabs = () => page.evaluate(() => window.__lumi.tabs());
  const pick = async t => { await page.locator('#main [data-id] .nm', { hasText: new RegExp('^' + t.replace(/[.()]/g, '\\$&') + '$') }).first().click(); };

  // Kind chips filter the folder at once
  await go(J('Downloads'));
  await page.locator('[data-act="filtermenu"]').click(); await page.waitForTimeout(150);
  const chipText = await page.locator('#menu').innerText();
  for (const c of ['Everything', 'Images', 'Videos', 'Documents', 'Apps']) ok(chipText.includes(c), `Filter offers ${c}`);
  await page.locator('#menu .mi', { hasText: 'Images' }).click(); await page.waitForTimeout(150);
  ok(JSON.stringify(await names()) === JSON.stringify(['IMG_4107.jpg']), `Images shows only images (${await names()})`);
  await page.keyboard.press('Escape'); await page.waitForTimeout(100);
  ok((await names()).length === 4, 'Esc shows everything again');
  ok((await page.locator('#status').innerText()).includes('4 items'), 'the status bar says what is inside');

  // Tabs: Ctrl+T, each keeps its place, Ctrl+Tab, Ctrl+W
  await page.keyboard.press('Control+t'); await page.waitForTimeout(250);
  ok((await tabs()).length === 2 && await loc() === 'home', 'Ctrl+T opens a Home tab');
  await go(J('Music'));
  await page.keyboard.press('Control+Tab'); await page.waitForTimeout(250);
  ok(await loc() === J('Downloads'), 'Ctrl+Tab goes back to the first tab, still in Downloads');
  await page.locator('#tablist .tab').nth(1).click(); await page.waitForTimeout(250);
  ok(await loc() === J('Music'), 'clicking a tab switches to it');
  await page.keyboard.press('Control+w'); await page.waitForTimeout(250);
  ok((await tabs()).length === 1 && await loc() === J('Downloads'), 'Ctrl+W closes the tab');
  await page.locator('#side .si', { hasText: 'Pictures' }).click({ button: 'middle' }); await page.waitForTimeout(250);
  ok((await tabs()).length === 2 && await loc() === J('Pictures'), 'middle click opens a place in a new tab');
  await page.keyboard.press('Control+w'); await page.waitForTimeout(200);
  // A folder opened from outside goes to its own tab while the window is open
  await page.evaluate(p => window.__lumi.onHost({ cmd: 'open', path: p }), J('Videos')); await page.waitForTimeout(250);
  ok((await tabs()).length === 2 && await loc() === J('Videos'), 'opening a folder from Windows adds a tab');
  await page.evaluate(() => window.__lumi.onHost({ cmd: 'hidden' })); await page.waitForTimeout(100);
  await page.evaluate(p => window.__lumi.onHost({ cmd: 'open', path: p }), J('Desktop')); await page.waitForTimeout(250);
  ok((await tabs()).length === 3 && await loc() === J('Desktop'), 'closing the window keeps the tabs');
  await page.evaluate(() => window.__lumi.onHost({ cmd: 'hidden' })); await page.evaluate(() => window.__lumi.onHost({ cmd: 'open', path: 'pc' })); await page.waitForTimeout(150);
  ok((await tabs()).length === 3 && await loc() === J('Desktop'), 'and just opening it again changes none');
  await page.evaluate(p => window.__lumi.restoreTabs(p, { l: ['home', p], i: 0 }), J('Music'));
  ok((await tabs()).length === 2 && await loc() === J('Music'), 'they come back after a restart, on the one asked for');
  await page.keyboard.press('Control+w'); await page.waitForTimeout(100);

  // Ctrl+K: go anywhere
  await page.keyboard.press('Control+k'); await page.waitForTimeout(150);
  ok(await page.locator('#pal').count() === 1, 'Ctrl+K opens Go anywhere');
  await page.keyboard.type('lect'); await page.waitForTimeout(450);
  ok((await page.locator('#pal .pres').innerText()).includes('Lecture_07.pdf'), 'finds a file in another folder as you type');
  await page.keyboard.press('Control+Enter'); await page.waitForTimeout(350);
  ok(await loc() === J('Downloads') && await page.locator('#main [data-id].sel .nm', { hasText: 'Lecture_07.pdf' }).count() === 1, 'Ctrl+Enter shows it selected in its folder');
  await page.keyboard.press('Control+k'); await page.waitForTimeout(150);
  await page.keyboard.type('semes'); await page.waitForTimeout(450);
  await page.keyboard.press('Enter'); await page.waitForTimeout(300);
  ok(await loc() === J('Documents', 'College', 'Semester 5'), 'Enter opens a found folder');
  await page.keyboard.press('Control+k'); await page.waitForTimeout(150);
  await page.keyboard.type('img'); await page.locator('#pal .chip', { hasText: 'Images' }).click(); await page.waitForTimeout(450);
  const res = await page.locator('#pal .pres .pr .nm').allInnerTexts();
  ok(res.length > 0 && res.every(n => /\.jpg$/.test(n)), `the Images chip keeps only images (${res.slice(0, 4)})`);
  await page.keyboard.press('Escape'); await page.waitForTimeout(100);
  ok(await page.locator('#pal').count() === 0, 'Esc closes it');

  // Recycle Bin: inside Lumi Files, restore and delete forever
  await go(J('Desktop')); await pick('todo.txt'); await page.keyboard.press('Delete'); await page.waitForTimeout(300);
  await page.locator('#side .si', { hasText: 'Recycle Bin' }).click(); await page.waitForTimeout(400);
  ok((await names()).includes('todo.txt'), 'deleted files show in the Recycle Bin');
  ok((await page.locator('#main .row', { hasText: 'todo.txt' }).innerText()).includes('Desktop'), 'with where they were');
  await pick('todo.txt'); await page.locator('#bar .cmd', { hasText: 'Restore' }).click(); await page.waitForTimeout(400);
  ok(!(await names()).includes('todo.txt'), 'Restore takes it out of the bin');
  await go(J('Desktop'));
  ok((await names()).includes('todo.txt'), 'and puts it back where it was');
  await pick('todo.txt'); await page.keyboard.press('Delete'); await page.waitForTimeout(300);
  await page.locator('#side .si', { hasText: 'Recycle Bin' }).click(); await page.waitForTimeout(400);
  await pick('todo.txt'); await page.keyboard.press('Delete'); await page.waitForTimeout(400);
  ok(!(await names()).includes('todo.txt'), 'Delete in the bin deletes for good');

  // Two files deleted from the same place are two items: only the picked one goes
  await page.evaluate(p => { const e = { name: 'twice.txt', orig: p, dir: false, ext: 'txt' }; window.__mock.bin = { r1: { ...e, size: 1, deletedAt: 1e12 }, r2: { ...e, size: 2, deletedAt: 2e12 } }; }, J('Desktop', 'twice.txt'));
  await page.evaluate(() => window.__lumi.go('home')); await page.waitForTimeout(200);
  await page.evaluate(() => window.__lumi.go('bin')); await page.waitForTimeout(400);
  await page.locator('#main [data-id="bin:r1"] .nm').click(); await page.keyboard.press('Delete'); await page.waitForTimeout(400);
  ok((await page.evaluate(() => Object.keys(window.__mock.bin).join())) === 'r2', 'deleting one of two with the same name leaves the other');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'new: all passed';
}
