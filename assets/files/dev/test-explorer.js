// Explorer's commands, keys and drag behaviour with sample data. Load with make-loader.js first.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S), J = (...p) => [U, ...p].join(S);
  const go = async p => { await page.evaluate(x => window.__lumi.go(x), p); await page.waitForTimeout(250); };
  const item = t => page.locator('#main [data-id]:has(.nm:text-is("' + t + '"))').first();
  const log = () => page.evaluate(() => window.__hostlog || []);
  const clear = () => page.evaluate(() => { window.__hostlog = []; });
  const menuOf = async t => { await page.keyboard.press('Escape'); await item(t).locator('.nm').click({ button: 'right' }); await page.waitForTimeout(80); return page.locator('#menu').innerText(); };
  const names = () => page.$$eval('#main [data-id] .nm', n => n.map(x => x.textContent));
  await go(J('Documents')); await page.keyboard.press('Control+1'); await clear();

  // A file's menu has Explorer's commands, and they reach Windows by name
  let m = await menuOf('Resume_2026.pdf');
  for (const c of ['Cut', 'Copy', 'Rename', 'Share', 'Delete', 'Open with', 'Print', 'Compress to ZIP file', 'Copy as path', 'Create shortcut', 'Put a shortcut on the desktop', 'Show more options', 'Properties']) ok(m.includes(c), `a PDF's menu has ${c}`);
  for (const c of ['Run as administrator', 'Extract all', 'Rotate', 'Open in Terminal']) ok(!m.includes(c), `a PDF's menu leaves out ${c}`);
  for (const [l, v] of [['Print', 'print'], ['Compress to ZIP file', 'zip'], ['Create shortcut', 'link'], ['Share', 'Windows.ModernShare']]) {
    await menuOf('Resume_2026.pdf'); await page.locator('#menu .mi', { hasText: l }).first().click(); await page.waitForTimeout(80);
    ok((await log()).some(x => x.cmd === 'run' && x.verb === v && x.paths[0] === J('Documents', 'Resume_2026.pdf')), `${l} runs Windows' ${v}`);
  }
  // The icon row works like the rest
  await menuOf('ideas.md'); await page.locator('#menu .mrow .mi', { hasText: 'Rename' }).click(); await page.waitForTimeout(120);
  ok(await page.locator('#main input.rn').count() === 1, 'Rename in the top row renames'); await page.keyboard.press('Escape');
  // A folder's
  m = await menuOf('College');
  for (const c of ['Open in new tab', 'Open in Terminal', 'Paste into this folder', 'Pin to sidebar', 'Pin to Start']) ok(m.includes(c), `a folder's menu has ${c}`);
  ok(await page.locator('#menu .mrow .mi', { hasText: 'Share' }).isDisabled(), 'folders can\'t be shared');
  await page.keyboard.press('Escape');
  await item('ideas.md').locator('.nm').click(); await page.keyboard.press('Control+c');
  await menuOf('College'); await page.locator('#menu .mi', { hasText: 'Paste into this folder' }).click(); await page.waitForTimeout(350);
  await go(J('Documents', 'College')); ok((await names()).includes('ideas.md'), 'Paste into this folder pastes there');
  await page.keyboard.press('Control+z'); await page.waitForTimeout(300); await go(J('Documents'));
  // It fits a small window
  await page.setViewportSize({ width: 900, height: 420 }); await menuOf('Resume_2026.pdf');
  const r = await page.locator('#menu').boundingBox(); ok(r.y >= 0 && r.y + r.height <= 420, `the menu fits a small window (${JSON.stringify(r)})`);
  await page.keyboard.press('Escape'); await page.setViewportSize({ width: 1440, height: 900 }); await page.waitForTimeout(150);

  // Keys
  await item('ideas.md').locator('.nm').click(); await page.keyboard.press('ContextMenu'); await page.waitForTimeout(150);
  const mb = await page.locator('#menu').boundingBox().catch(() => null), ib = await item('ideas.md').boundingBox();
  ok(mb && Math.abs(mb.y - (ib.y + ib.height)) < 400 && (await page.locator('#menu').innerText()).includes('Properties'), 'the menu key opens the item\'s menu');
  await page.keyboard.press('Escape'); await clear(); await page.keyboard.press('F11'); ok((await log()).some(x => x.cmd === 'max'), 'F11 maximizes');
  await page.keyboard.press('F3'); ok(await page.evaluate(() => document.activeElement.id) === 'q', 'F3 searches'); await page.keyboard.press('Escape');
  await item('ideas.md').locator('.nm').click(); await page.keyboard.press('Control+d'); await page.waitForTimeout(400);
  ok(!(await names()).includes('ideas.md'), 'Ctrl+D deletes'); await page.keyboard.press('Control+z'); await page.waitForTimeout(300);
  ok((await names()).includes('ideas.md'), 'and undoes');

  // Details: a selected row drags by any part; an unselected one's blank part still draws a box
  const drag = async t => { await clear(); const b = await item(t).boundingBox(), x = b.x + b.width - 30, y = b.y + b.height / 2; await page.mouse.move(x, y); await page.mouse.down(); await page.mouse.move(x - 30, y + 12, { steps: 4 }); await page.mouse.up(); await page.waitForTimeout(80); return (await log()).filter(z => z.cmd === 'dragout').length; };
  await page.keyboard.press('Escape'); await page.keyboard.press('Escape');
  ok(await drag('ideas.md') === 0, 'an unselected row\'s blank part selects');
  await item('ideas.md').locator('.nm').click(); ok(await drag('ideas.md') === 1, 'a selected row drags by any part');

  // What the pointer says while our own files are dragged, also after leaving the window and coming back
  const over = (to, leave) => page.evaluate(async ([to, leave]) => {
    const dt = new DataTransfer(), el = document.querySelector(to);
    if (leave) document.dispatchEvent(new DragEvent('dragleave', { bubbles: true, dataTransfer: dt }));
    let got = null; const real = Object.getOwnPropertyDescriptor(DataTransfer.prototype, 'dropEffect').set;
    Object.defineProperty(dt, 'dropEffect', { set: v => { got = v; }, get: () => got });
    const ev = new DragEvent('dragover', { bubbles: true, cancelable: true }); Object.defineProperty(ev, 'dataTransfer', { value: dt });
    el.dispatchEvent(ev); return got;
  }, [to, leave]);
  const side = p => `#side [data-loc="${p.split(S).join(S + S)}"]`;
  ok(await over(side(J('Desktop'))) === 'move', 'same drive: move');
  ok(await over(side(J('Desktop')), true) === 'move', 'still a move after leaving the window and coming back');
  ok(await over(side(['E:', ''].join(S))) === 'copy', 'another drive: copy');
  await page.evaluate(() => window.__lumi.onHost({ cmd: 'dragend' }));
  ok(await over(side(J('Desktop'))) === 'copy', 'after the drag is over, others\' files copy');
  await page.evaluate(() => window.__lumi.onHost({ cmd: 'dragend' }));

  // Held over a tab, that tab comes forward
  await page.keyboard.press('Control+t'); await page.waitForTimeout(200); const n = await page.evaluate(() => window.__lumi.cur().loc);
  await over('#tablist [data-tab="0"]'); await page.waitForTimeout(1050);
  ok(n !== J('Documents') && await page.evaluate(() => window.__lumi.cur().loc) === J('Documents'), 'holding a drag over a tab opens it');
  await page.evaluate(() => window.__lumi.onHost({ cmd: 'dragend' }));

  // Drives are never cut or deleted
  await go('pc'); await clear();
  const before = await page.evaluate(() => Object.keys(window.__mock.bin || {}).length);
  await page.evaluate(d => { const s = window.__lumi.cur(); s.sel = new Set([d]); s.focus = d; }, ['C:', ''].join(S)); await page.keyboard.press('Delete'); await page.waitForTimeout(300);
  ok(await page.evaluate(() => Object.keys(window.__mock.bin || {}).length) === before && !(await page.locator('#toast').isVisible() && (await page.locator('#toast').innerText()).includes('Couldn’t')), 'Delete on a drive does nothing');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'explorer: all passed';
}
