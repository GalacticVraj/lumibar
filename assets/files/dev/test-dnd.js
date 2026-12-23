// Drag and drop with sample data. Load with make-loader.js first.
// The host's part (Windows' drag, reading dropped files) is replaced by onHost messages here.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  await page.evaluate(() => { try { localStorage.removeItem('lumi-views'); } catch (e) {} });
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S), J = (...p) => [U, ...p].join(S);
  const names = () => page.$$eval('#main [data-id] .nm', n => n.map(x => x.textContent));
  const go = async p => { await page.evaluate(x => window.__lumi.go(x), p); await page.waitForTimeout(250); };
  const loc = () => page.evaluate(() => window.__lumi.cur().loc);

  await page.evaluate(() => { window.__hostlog = []; });
  // Dragging an item asks the host for Windows' drag, with the item's path
  await go(J('Documents'));
  const nm = page.locator('#main [data-id] .nm', { hasText: 'ideas.md' }); const b = await nm.boundingBox();
  await page.mouse.move(b.x + 5, b.y + 5); await page.mouse.down(); await page.mouse.move(b.x + 40, b.y + 30, { steps: 4 }); await page.mouse.up();
  const sent = await page.evaluate(() => (window.__hostlog || []).filter(m => m.cmd === 'dragout'));
  ok(sent.length === 1 && sent[0].paths.length === 1 && sent[0].paths[0] === J('Documents', 'ideas.md'), `dragging starts Windows' drag with the item (${JSON.stringify(sent)})`);

  // A folder under a drag lights up
  const dt = await page.evaluateHandle(() => new DataTransfer());
  await page.dispatchEvent('#main [data-id]:has(.nm:text-is("College"))', 'dragover', { dataTransfer: dt });
  ok(await page.locator('#main [data-id].drop .nm', { hasText: 'College' }).count() === 1, 'a folder under the drag is highlighted');
  await page.dispatchEvent('#main', 'dragleave', { dataTransfer: dt });

  // Dropped on a folder on the same drive: moved; Ctrl+Z puts it back
  await page.evaluate(m => window.__lumi.onHost(m), { cmd: 'dropped', paths: [J('Desktop', 'todo.txt')], dest: J('Documents', 'College'), copy: false, move: false }); await page.waitForTimeout(300);
  await go(J('Documents', 'College'));
  ok((await names()).includes('todo.txt'), 'same drive: the drop moves it');
  await go(J('Desktop'));
  ok(!(await names()).includes('todo.txt'), 'and it left where it was');
  await page.keyboard.press('Control+z'); await page.waitForTimeout(300);
  ok((await names()).includes('todo.txt'), 'Ctrl+Z moves it back');

  // Another drive: copied
  await page.evaluate(m => window.__lumi.onHost(m), { cmd: 'dropped', paths: [J('Desktop', 'todo.txt')], dest: ['E:', 'Projects'].join(S), copy: false, move: false }); await page.waitForTimeout(300);
  ok((await names()).includes('todo.txt'), 'another drive: the original stays');
  await go(['E:', 'Projects'].join(S));
  ok((await names()).includes('todo.txt'), 'and a copy lands there');

  // Another server: copied too, and undoing a drop that merged with something leaves it alone
  const kept = await page.evaluate(async () => {
    const S = String.fromCharCode(92), a = [S, 'one', 'pub'].join(S), b = [S, 'two', 'pub'].join(S), f = window.__mock.files;
    f[a] = [{ name: 'u.txt', path: a + S + 'u.txt', dir: false, ext: 'txt', size: 1, modified: 1 }]; f[b] = []; window.__mock.replaced = true;
    window.__lumi.onHost({ cmd: 'dropped', paths: [a + S + 'u.txt'], dest: b, copy: false, move: false });
    await new Promise(r => setTimeout(r, 300)); window.__mock.replaced = false; return [f[a].length, f[b].length].join();
  });
  ok(kept === '1,1', `another server: a copy, the original stays (${kept})`);
  await page.keyboard.press('Control+z'); await page.waitForTimeout(300);
  ok((await page.locator('#toast').textContent()).includes('Couldn’t undo'), 'a merge says it can\'t be undone');

  // A folder can't go into itself
  await page.evaluate(m => window.__lumi.onHost(m), { cmd: 'dropped', paths: [J('Documents', 'College')], dest: J('Documents', 'College'), copy: false, move: false }); await page.waitForTimeout(300);
  await go(J('Documents'));
  ok((await names()).includes('College'), 'dropping a folder onto itself does nothing');

  // Holding a drag over a folder opens it
  await page.dispatchEvent('#main [data-id]:has(.nm:text-is("Taxes"))', 'dragover', { dataTransfer: dt });
  await page.waitForTimeout(1100);
  await page.dispatchEvent('#main', 'dragover', { dataTransfer: dt });
  ok(await loc() === J('Documents', 'Taxes'), 'holding over a folder opens it');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'dnd: all passed';
}
