// A ZIP opens like a folder, and nothing in it can be changed. Load with make-loader.js first.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const S = String.fromCharCode(92), D = ['E:', 'Projects'].join(S);
  const wait = (n = 300) => page.waitForTimeout(n), loc = () => page.evaluate(() => window.__lumi.cur().loc);
  const item = t => page.locator('#main [data-id]:has(.nm:text-is("' + t + '"))').first();
  const names = () => page.$$eval('#main [data-id] .nm', n => n.map(x => x.textContent)), crumbs = () => page.$$eval('#crumbs .crumb', n => n.map(x => x.textContent.trim()));
  await page.evaluate(p => window.__lumi.go(p), D); await wait(); await page.keyboard.press('Control+1');
  const zip = (await names()).find(n => /\.zip$/.test(n)); ok(zip, 'the sample has a ZIP'); if (!zip) throw new Error('no zip');
  await item(zip).locator('.nm').dblclick(); await wait(500);
  ok((await names()).includes('inside.txt'), 'double-click shows what is in it: ' + (await names()));
  let c = await crumbs(); ok(c.at(-1) === zip && c.at(-2) === 'Projects', 'the address is the ZIP in its folder: ' + c);
  const before = await loc();
  await item('inside.txt').locator('.nm').click(); await page.keyboard.press('Delete'); await wait(400);
  ok((await names()).includes('inside.txt') && (await page.locator('#toast').innerText()).includes('ZIP'), 'nothing in it can be deleted');
  await page.keyboard.press('F2'); await wait(100); ok(await page.locator('#main input.rn').count() === 0, 'or renamed');
  await page.keyboard.press('Control+x'); await wait(100); ok(await page.locator('#main .cut').count() === 0, 'or cut');
  await item('docs').locator('.nm').dblclick(); await wait(400); c = await crumbs();
  ok((await names()).includes('deep.txt') && c.at(-1) === 'docs' && c.at(-2) === zip, 'folders in it open: ' + c);
  await item('deep.txt').locator('.nm').click(); await page.keyboard.press('Control+c'); await wait(100);
  await page.locator('#up').click(); await wait(400); ok(await loc() === before, 'up goes back to the ZIP');
  await page.locator('#up').click(); await wait(400); ok(await loc() === D, 'and then to its folder, got ' + await loc());
  await page.keyboard.press('Control+v'); await wait(400); ok((await names()).includes('deep.txt'), 'a file copied from it pastes');
  // Opened from outside (Explorer, the desktop)
  await page.evaluate(p => window.__lumi.onHost({ cmd: 'open', path: p }), D + S + zip); await wait(700);
  ok((await names()).includes('inside.txt'), 'a ZIP opened from outside opens too: ' + await loc());
  if (fails.length) throw new Error(fails.join(' | '));
  return 'zip: all passed';
}
