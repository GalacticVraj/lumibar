// File operations with sample data. Load with make-loader.js first.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  await page.evaluate(() => { try { localStorage.removeItem('lumi-views'); } catch (e) {} });
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S), J = (...p) => [U, ...p].join(S);
  const names = () => page.$$eval('#main [data-id] .nm', n => n.map(x => x.textContent));
  const pick = async t => { await page.locator('#main [data-id] .nm', { hasText: new RegExp('^' + t.replace(/[.()]/g, '\\$&') + '$') }).first().click(); };
  const go = async p => { await page.evaluate(x => window.__lumi.go(x), p); await page.waitForTimeout(250); };

  await page.evaluate(() => { window.__hostlog = []; });
  // Copy and paste into another folder, then undo
  await go(J('Documents')); await pick('ideas.md'); await page.keyboard.press('Control+c');
  await go(J('Documents', 'College')); await page.locator('#main').click({ position: { x: 600, y: 500 } }); await page.keyboard.press('Control+v'); await page.waitForTimeout(300);
  ok((await names()).includes('ideas.md'), 'Ctrl+C, Ctrl+V copies into this folder');
  ok(await page.locator('#main [data-id].sel .nm', { hasText: 'ideas.md' }).count() === 1, 'and selects the copy');
  await page.keyboard.press('Control+z'); await page.waitForTimeout(300);
  ok(!(await names()).includes('ideas.md'), 'Ctrl+Z undoes the copy');
  await page.keyboard.press('Control+y'); await page.waitForTimeout(300);
  ok((await names()).includes('ideas.md'), 'Ctrl+Y does it again');
  await page.keyboard.press('Control+z'); await page.waitForTimeout(300);
  ok(!(await names()).includes('ideas.md'), 'and it can be undone again');

  // Rename in place, then undo
  await go(J('Documents')); await pick('Budget_2026.xlsx'); await page.keyboard.press('F2'); await page.waitForTimeout(100);
  ok(await page.locator('#main input.rn').count() === 1, 'F2 edits the name in place');
  await page.locator('#main input.rn').fill('Budget-final.xlsx'); await page.keyboard.press('Enter'); await page.waitForTimeout(300);
  ok((await names()).includes('Budget-final.xlsx') && !(await names()).includes('Budget_2026.xlsx'), 'Enter renames');
  await page.keyboard.press('Control+z'); await page.waitForTimeout(300);
  ok((await names()).includes('Budget_2026.xlsx'), 'Ctrl+Z renames it back');

  // Delete to the Recycle Bin, Undo from the toast
  await go(J('Desktop')); await pick('todo.txt'); await page.keyboard.press('Delete'); await page.waitForTimeout(300);
  ok(!(await names()).includes('todo.txt'), 'Delete removes it');
  ok((await page.locator('#toast').textContent()).includes('Recycle Bin'), 'and says where it went');
  await page.locator('#toast button', { hasText: 'Undo' }).click(); await page.waitForTimeout(300);
  ok((await names()).includes('todo.txt'), 'Undo brings it back');

  // One of two is locked: Undo brings back the one that went, not something older
  await page.evaluate(p => { window.__mock.locked = p; }, J('Desktop', 'IMG_3988.jpg'));
  await pick('todo.txt'); await page.locator('#main [data-id] .nm', { hasText: 'IMG_3988.jpg' }).click({ modifiers: ['Control'] });
  await page.keyboard.press('Delete'); await page.waitForTimeout(400);
  ok(!(await names()).includes('todo.txt') && (await names()).includes('IMG_3988.jpg'), 'a locked file stays, the other goes');
  await page.keyboard.press('Control+z'); await page.waitForTimeout(300);
  ok((await names()).includes('todo.txt'), 'and Ctrl+Z brings that one back');
  await page.evaluate(() => { window.__mock.locked = null; });

  // New folder: created, selected, and named in place
  await go(J('Documents')); await page.keyboard.press('Control+Shift+N'); await page.waitForTimeout(300);
  ok(await page.locator('#main input.rn').count() === 1, 'a new folder starts with its name being edited');
  await page.locator('#main input.rn').fill('Projects 2026'); await page.keyboard.press('Enter'); await page.waitForTimeout(300);
  ok((await names()).includes('Projects 2026') && !(await names()).includes('New folder'), 'and takes the typed name');

  // Cut shows faded, paste moves
  await pick('Resume_2026.pdf'); await page.keyboard.press('Control+x'); await page.waitForTimeout(150);
  ok(await page.locator('#main [data-id].cut .nm', { hasText: 'Resume_2026.pdf' }).count() === 1, 'cut items look faded');
  await go(J('Documents', 'Taxes')); await page.locator('#main').click({ position: { x: 600, y: 500 } }); await page.keyboard.press('Control+v'); await page.waitForTimeout(300);
  ok((await names()).includes('Resume_2026.pdf'), 'paste after cut moves it here');
  await go(J('Documents'));
  ok(!(await names()).includes('Resume_2026.pdf'), 'and it left its old folder');

  // The command bar and the right-click menu have the operations
  for (const c of ['New', 'Cut', 'Copy', 'Paste', 'Rename', 'Delete']) ok(await page.locator(`#bar .cmd[aria-label^="${c} "]:visible`).count() === 1, `command bar has ${c}`);
  await page.locator('#main [data-id] .nm', { hasText: 'ideas.md' }).click({ button: 'right' }); await page.waitForTimeout(150);
  const menu = await page.locator('#menu').innerText();
  for (const c of ['Cut', 'Copy', 'Rename', 'Delete', 'Show more options', 'Properties']) ok(menu.includes(c), `right-click menu has ${c}`);
  await page.locator('#menu .mi', { hasText: 'More options' }).click(); await page.waitForTimeout(100);
  const log = () => page.evaluate(() => window.__hostlog || []);
  ok((await log()).some(m => m.cmd === 'shellmenu' && m.paths[0] === J('Documents', 'ideas.md')), 'More options asks for Windows\' menu');
  await page.locator('#main [data-id] .nm', { hasText: 'ideas.md' }).click({ button: 'right', modifiers: ['Shift'] }); await page.waitForTimeout(100);
  ok(!(await page.locator('#menu').count()) && (await log()).filter(m => m.cmd === 'shellmenu').length === 2, 'Shift+right-click goes straight to Windows\' menu');
  await page.keyboard.press('Alt+Enter'); await page.waitForTimeout(100);
  ok((await log()).some(m => m.cmd === 'props'), 'Alt+Enter opens Properties');
  await page.evaluate(() => window.__lumi.onHost({ cmd: 'verb', verb: 'rename' })); await page.waitForTimeout(100);
  ok(await page.locator('#main input.rn').count() === 1, 'Rename picked in Windows\' menu renames in place');
  await page.keyboard.press('Escape');

  // Columns: clicking a folder opens it, and it's still what Rename, Copy and Delete act on
  await go(J('Documents')); await page.keyboard.press('Control+4'); await page.waitForTimeout(200);
  const inDocs = () => page.evaluate(d => window.__lumi.E.get(d).kids.map(k => k.split(String.fromCharCode(92)).pop()), J('Documents'));
  await page.locator('#cols [data-id]', { hasText: 'Taxes' }).first().click(); await page.waitForTimeout(250);
  ok(!(await page.locator('#bar [data-act="del"]').isDisabled()), 'Columns: Delete is on for the folder you clicked');
  await page.keyboard.press('F2'); await page.waitForTimeout(100);
  ok(await page.locator('#main input.rn').count() === 1, 'Columns: F2 renames the folder you clicked');
  await page.locator('#main input.rn').fill('Taxes 2026'); await page.keyboard.press('Enter'); await page.waitForTimeout(300);
  ok(await page.evaluate(() => window.__lumi.cur().loc) === J('Documents', 'Taxes 2026'), 'Columns: and stays in it');
  await page.keyboard.press('Delete'); await page.waitForTimeout(500);
  ok(!(await inDocs()).includes('Taxes 2026') && await page.evaluate(() => window.__lumi.cur().loc) === J('Documents'), 'Columns: Delete takes it away and steps out');
  await page.keyboard.press('Control+z'); await page.waitForTimeout(300);
  ok((await inDocs()).includes('Taxes 2026'), 'Columns: Ctrl+Z brings it back');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'ops: all passed';
}
