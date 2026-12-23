// Browsing with sample data (simple version). Load with make-loader.js first.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  await page.evaluate(() => { try { localStorage.removeItem('lumi-views'); } catch (e) {} });
  const U = ['C:', 'Users', 'you'].join(String.fromCharCode(92)), J = (...p) => [U, ...p].join(String.fromCharCode(92));
  const side = t => page.locator('#side .si', { hasText: t }).first();
  const crumbs = () => page.locator('#crumbs').innerText();
  const names = () => page.$$eval('#main [data-id] .nm', n => n.map(x => x.textContent));
  const item = t => page.locator('#main [data-id]').filter({ has: page.locator('.nm', { hasText: new RegExp('^' + t.replace(/[.*+?^${}()|[\]\\]/g, '\\$&') + '$') }) }).first();
  const loc = () => page.evaluate(() => window.__lumi.cur().loc);

  const sideText = await page.locator('#side').innerText();
  for (const w of ['Home', 'Desktop', 'Downloads', 'Documents', 'Pictures', 'Music', 'Videos', 'This PC', 'Windows (C:)', 'Recycle Bin']) ok(sideText.includes(w), `sidebar shows ${w}`);

  // Back, Forward, Up
  await side('Documents').click(); await page.waitForTimeout(250);
  ok((await crumbs()).includes('Documents'), 'Documents opens');
  await item('College').dblclick(); await page.waitForTimeout(250);
  ok((await crumbs()).includes('College'), 'double-click opens a folder');
  await page.locator('#back').click(); await page.waitForTimeout(250);
  ok(await loc() === J('Documents'), 'Back');
  await page.locator('#fwd').click(); await page.waitForTimeout(250);
  ok(await loc() === J('Documents', 'College'), 'Forward');
  await page.locator('#up').click(); await page.waitForTimeout(250);
  ok(await loc() === J('Documents'), 'Up');

  // Address bar: click, type a path, Enter
  await page.locator('#crumbs').click({ position: { x: 600, y: 10 } }); await page.waitForTimeout(150);
  ok(await page.locator('#addr').isVisible(), 'clicking the address bar makes it editable');
  await page.locator('#addr').fill(J('Music')); await page.keyboard.press('Enter'); await page.waitForTimeout(300);
  ok(await loc() === J('Music'), 'typing a path goes there');
  await side('Documents').click(); await page.waitForTimeout(250);

  // Newest first from the start, folders among the files; by name, folders come first
  const order = () => page.evaluate(() => window.__lumi.order().map(p => { const e = window.__lumi.E.get(p); return { m: e.modified, dir: e.dir, n: e.name }; }));
  await side('Downloads').click(); await page.waitForTimeout(250);
  let o = await order();
  ok(o.length > 3 && o.every((e, i) => !i || o[i - 1].m >= e.m), 'newest first by default');
  await page.locator('[data-sort="name"]').click(); await page.waitForTimeout(200); o = await order();
  ok(o.every((e, i) => !i || o[i - 1].dir >= e.dir), 'by name, folders first');
  await page.locator('[data-sort="date"]').click(); await page.waitForTimeout(200);
  await side('Documents').click(); await page.waitForTimeout(250); o = await order();
  ok(o.some((e, i) => i && e.dir && !o[i - 1].dir) && o.every((e, i) => !i || o[i - 1].m >= e.m), 'by date, folders sit among the files');

  // Views and sorting
  await page.locator('[data-view="grid"]').click(); await page.waitForTimeout(200);
  ok(await page.locator('#main .tile[data-id]').count() > 0, 'grid view');
  await page.locator('[data-view="details"]').click(); await page.waitForTimeout(200);
  ok(await page.locator('#main .row[data-id]').count() > 0, 'details view');
  await page.locator('[data-sort="size"]').click(); await page.waitForTimeout(200);
  const bySize = await names();
  ok(bySize.indexOf('Budget_2026.xlsx') > bySize.indexOf('ideas.md') || bySize.indexOf('Resume_2026.pdf') < bySize.indexOf('ideas.md'), 'sorting by size reorders');
  await page.locator('[data-sort="name"]').click(); await page.waitForTimeout(200);

  // Thumbnails fall back to a plain tile; odd names render
  ok(await item('Resume_2026.pdf').locator('.ft').count() === 1, 'files without a thumbnail show their type tile');
  ok(await item('a #%&+ é.txt').count() === 1, 'odd name renders');

  // Locked folder: a stray 'gone' from the server must not bounce it away
  await item('Locked').dblclick(); await page.waitForTimeout(300);
  ok(await page.locator('#main .empty .btn', { hasText: 'Properties' }).count() === 1, 'a locked folder offers Properties (its Security tab)');
  await page.evaluate(p => window.__mock.fire(p, 'gone'), J('Documents', 'Locked')); await page.waitForTimeout(300);
  ok(await loc() === J('Documents', 'Locked'), 'and stays put after a stray gone');

  // Missing folder: go to the nearest one that exists
  await page.evaluate(p => window.__lumi.go(p), J('Documents', 'Ghost')); await page.waitForTimeout(400);
  ok(await loc() === J('Documents'), 'a missing folder lands on its parent');
  ok((await page.locator('#toast').textContent()).includes('no longer exists'), 'and says so');

  // Coming back re-reads the folder
  await side('Downloads').click(); await page.waitForTimeout(250);
  await side('Desktop').click(); await page.waitForTimeout(250);
  await page.evaluate(p => window.__mock.files[p].push({ name: 'fresh.txt', path: p + String.fromCharCode(92) + 'fresh.txt', dir: false, size: 10, modified: Date.now(), ext: 'txt', hidden: false, system: false, online_only: false }), J('Downloads'));
  await page.locator('#back').click(); await page.waitForTimeout(400);
  ok((await names()).includes('fresh.txt'), 'returning to a folder shows what changed meanwhile');

  // Closing the window stops watching
  const before = await page.evaluate(() => window.__mock.closed);
  await page.evaluate(() => window.__lumi.onHost({ cmd: 'hidden' })); await page.waitForTimeout(100);
  ok(await page.evaluate(() => window.__mock.closed) === before + 1, 'hidden stops the folder watch');
  await page.evaluate(() => window.__lumi.onHost({ cmd: 'shown' })); await page.waitForTimeout(200);
  ok(await page.evaluate(() => Object.keys(window.__mock.listeners).length) === 1, 'shown watches again');

  // Drives leaving, extensions hidden on request
  await page.evaluate(() => { window.__mock.drives = window.__mock.drives.filter(d => !d.root.startsWith('E')); window.__lumi.onHost({ cmd: 'drives' }); });
  await page.waitForTimeout(300);
  ok(!(await page.locator('#side').innerText()).includes('(E:)'), 'a removed drive leaves the sidebar');
  await side('Documents').click(); await page.waitForTimeout(250);
  await page.locator('#main').click({ button: 'right', position: { x: 500, y: 600 } }); await page.waitForTimeout(150);
  await page.locator('#menu .mi', { hasText: 'Show file extensions' }).click(); await page.waitForTimeout(300);
  const plain = await names();
  ok(plain.includes('Budget_2026') && !plain.includes('Budget_2026.xlsx'), 'extensions hidden on request');

  // One quiet accent everywhere: places don't recolour the window
  const acc = () => page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue('--acc').trim());
  await side('Downloads').click(); await page.waitForTimeout(300); const a1 = await acc();
  await side('Pictures').click(); await page.waitForTimeout(300);
  ok(await acc() === a1, `the accent stays the same (${a1} / ${await acc()})`);
  await page.evaluate(p => window.__lumi.go(p), J('Pictures', 'Camera Roll')); await page.waitForTimeout(300);
  ok((await page.locator('#tablist .tab.on span').innerText()).trim() === 'Camera Roll', 'the tab is named after the folder');
  // Match Windows, dark or light, from View: applies at once and is remembered
  await page.locator('[data-act="viewmenu"]').click(); await page.waitForTimeout(150);
  const vm = await page.locator('#menu').innerText();
  ok(['Match Windows', 'Dark', 'Light'].every(w => vm.includes(w)), 'View offers Match Windows, Dark and Light');
  await page.locator('#menu .mi', { hasText: /Light$/ }).click(); await page.waitForTimeout(150);
  ok(await page.evaluate(() => document.documentElement.classList.contains('light')), 'light applies');
  const saved = await page.evaluate(() => { try { return localStorage.getItem('lumi-mode'); } catch (e) { return 'no storage here'; } });
  ok(saved === 'light' || saved === 'no storage here', `and is remembered (${saved})`);
  await page.evaluate(() => { try { localStorage.removeItem('lumi-mode'); } catch (e) {} document.documentElement.classList.remove('light'); });
  // Nothing sends you to Explorer
  await side('Documents').click(); await page.waitForTimeout(250);
  await page.locator('#main').click({ button: 'right', position: { x: 500, y: 600 } }); await page.waitForTimeout(150);
  let words = await page.locator('#menu').innerText(); await page.keyboard.press('Escape');
  await item('ideas').click({ button: 'right' }); await page.waitForTimeout(150);
  words += await page.locator('#menu').innerText(); await page.keyboard.press('Escape');
  await side('Desktop').click({ button: 'right' }); await page.waitForTimeout(150);
  words += await page.locator('#menu').innerText(); await page.keyboard.press('Escape');
  words += await page.locator('#bar').innerText();
  ok(!/Explorer/.test(words), 'no menu or button opens Explorer');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'browse: all passed';
}
