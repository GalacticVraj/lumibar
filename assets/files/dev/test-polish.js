// Native details: title-bar double-click, New > Text Document, Windows-style menus and wording.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S), J = (...p) => [U, ...p].join(S);
  const go = async p => { await page.evaluate(x => window.__lumi.go(x), p); await page.waitForTimeout(250); };
  const log = () => page.evaluate(() => window.__hostlog || []);
  await page.evaluate(() => { window.__hostlog = []; });

  // The title bar: a click does nothing, pressing and moving moves the window, a double-click
  // maximizes (and never starts a move, which would swallow the second click)
  const nt = await page.locator('#newtab').boundingBox(), t = { x: nt.x + nt.width + 60, y: nt.y + 12 };
  await page.mouse.click(t.x, t.y); await page.waitForTimeout(100);
  ok(!(await log()).some(m => m.cmd === 'drag'), `a plain click doesn't grab the window (${JSON.stringify(await log())})`);
  await page.mouse.dblclick(t.x, t.y); await page.waitForTimeout(100);
  let l = await log();
  ok(l.filter(m => m.cmd === 'max').length === 1 && !l.some(m => m.cmd === 'drag'), `double-click maximizes, once, without a move (${JSON.stringify(l)})`);
  await page.evaluate(() => { window.__hostlog = []; });
  await page.mouse.move(t.x, t.y); await page.mouse.down(); await page.mouse.move(t.x + 12, t.y + 3, { steps: 3 }); await page.mouse.up(); await page.waitForTimeout(100);
  l = await log();
  ok(l.filter(m => m.cmd === 'drag').length === 1 && !l.some(m => m.cmd === 'max'), `press and move drags the window (${JSON.stringify(l)})`);
  await page.evaluate(() => { window.__hostlog = []; });

  // New > Text Document, named in place like Explorer
  await go(J('Documents'));
  await page.locator('[data-act="newmenu"]').click(); await page.waitForTimeout(150);
  const nm = await page.locator('#menu').innerText();
  ok(nm.includes('Folder') && nm.includes('Text Document'), `New offers Folder and Text Document (${nm.replace(/\n/g, ' | ')})`);
  await page.locator('#menu .mi', { hasText: 'Text Document' }).click(); await page.waitForTimeout(300);
  ok(await page.locator('#main input.rn').count() === 1 && (await page.locator('#main input.rn').inputValue()) === 'New Text Document.txt', 'a new text document starts with its name being edited');
  await page.keyboard.press('Enter'); await page.waitForTimeout(200);

  // Menus look like Windows 11's: icons, real checkmarks, Ctrl+X style shortcuts
  await page.locator('#main [data-id] .nm', { hasText: 'ideas.md' }).click({ button: 'right' }); await page.waitForTimeout(150);
  ok(await page.locator('#menu .mi .fl').count() >= 4, 'menu items have Windows icons');
  const mt = await page.locator('#menu').innerText();
  ok(await page.locator('#menu .mi[title="Cut (Ctrl+X)"]').count() === 1 && mt.includes('Ctrl+Shift+C') && !mt.includes('Ctrl X') && !/⇧/.test(mt), `shortcuts read like Windows (${mt.replace(/\n/g, ' | ')})`);
  ok(mt.includes('Show more options'), 'Windows\' wording: Show more options');
  await page.keyboard.press('Escape');
  await page.locator('[data-act="viewmenu"]').click(); await page.waitForTimeout(150);
  const vt = await page.locator('#menu').innerText();
  ok(!vt.includes('✓') && await page.locator('#menu .mi .ck').count() >= 1, 'checked items use a real checkmark, not a ✓ character');
  await page.keyboard.press('Escape');

  // Plain Windows wording, no chatty hints
  await page.locator('#main [data-id] .nm', { hasText: 'ideas.md' }).click(); await page.keyboard.press('Control+c'); await page.waitForTimeout(200);
  ok(await page.locator('#toast').isHidden(), 'copying shows no toast, like Explorer');
  await go(J('Documents', 'Taxes'));
  ok((await page.locator('#main .empty').innerText()).trim() === 'This folder is empty.', `an empty folder says "This folder is empty." (${await page.locator('#main .empty').innerText()})`);
  ok(!(await page.locator('#search').innerText()).includes('Ctrl'), 'no shortcut badge in the search box');

  // Designer touch: Home's header with the bloom from the side; illustrated empty states
  await page.evaluate(() => window.__lumi.go('home')); await page.waitForTimeout(250);
  ok(await page.locator('#main .homehero svg.bloom').count() === 1, 'Home has the bloom header');
  ok((await page.locator('#main .homehero').innerText()).includes('free'), 'with free space beside it');
  await go(J('Documents', 'Taxes'));
  ok(await page.locator('#main .empty svg.ill').count() === 1, 'an empty folder has an illustration');
  await page.locator('#side .si', { hasText: 'Recycle Bin' }).click(); await page.waitForTimeout(300);
  ok(await page.locator('#main .empty svg.ill').count() === 1, 'so does an empty Recycle Bin');

  // An HTML file previews as a page (locked down), not as its code
  await page.evaluate(([d, S]) => { window.__mock.files[d].push({ name: 'page.html', path: d + S + 'page.html', dir: false, size: 900, modified: Date.now(), ext: 'html', hidden: false, system: false, online_only: false }); }, [J('Documents'), S]);
  await go(J('Documents'));
  await page.locator('#main [data-id] .nm', { hasText: 'page.html' }).click(); await page.keyboard.press('Space'); await page.waitForTimeout(250);
  ok(await page.locator('#pv iframe[sandbox=""]').count() === 1 && await page.locator('#pv pre').count() === 0, 'HTML previews as a page in a locked-down frame');
  await page.keyboard.press('Escape');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'polish: all passed';
}
