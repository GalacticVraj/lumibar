// Variety in the art, This PC's opening, resizable columns, drag auto-scroll, the Preview pane.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S), J = (...p) => [U, ...p].join(S);
  const go = async p => { await page.evaluate(x => window.__lumi.go(x), p); await page.waitForTimeout(250); };

  // Variety: folders in one place don't all get the same scene
  const seen = new Set();
  for (const p of [J('Documents'), J('Documents', 'College'), J('Documents', 'College', 'Semester 5'), J('Desktop'), J('Downloads'), J('Music'), J('Videos')]) {
    await go(p); const v = await page.evaluate(() => { const s = document.querySelector('#scene'); return s && !s.hidden ? s.dataset.k + '/' + s.dataset.v : null; });
    if (v) seen.add(v.split('/')[1]);
  }
  ok(seen.size >= 2, `scenes vary between folders (${[...seen]})`);

  // This PC opens with its drives cascading in and their bars filling
  await page.evaluate(() => window.__lumi.go('pc')); await page.waitForTimeout(60);
  const anim = await page.evaluate(() => [...document.querySelectorAll('#main .card.dv')].map(c => getComputedStyle(c).animationName + '|' + getComputedStyle(c.querySelector('.meter i')).animationName));
  ok(anim.length === 2 && anim.every(a => /popin/.test(a) && /fill/.test(a)), `drives cascade in and bars fill (${anim})`);
  await page.waitForTimeout(1200);
  ok(/188(\.0)? GB free/.test(await page.locator('#main .card.dv').first().innerText()), 'free space counts up to the real figure');

  // Columns: drag a divider to resize; it's remembered
  await go(J('Documents'));
  const before = await page.locator('#main .row .c2').first().boundingBox();
  const g = await page.locator('#main .hdr .colgrip').nth(1).boundingBox();
  await page.mouse.move(g.x + g.width / 2, g.y + g.height / 2); await page.mouse.down(); await page.mouse.move(g.x + 80, g.y + g.height / 2, { steps: 6 }); await page.mouse.up(); await page.waitForTimeout(100);
  const after = await page.locator('#main .row .c2').first().boundingBox();
  ok(after.width > before.width + 50, `dragging the divider widens the column (${Math.round(before.width)} → ${Math.round(after.width)})`);
  ok(await page.evaluate(() => window.__lumi.cur().sort.k) === 'date', 'resizing doesn\'t sort');

  // Dragging files near the bottom edge scrolls the list
  await page.evaluate(p => window.__lumi.go(p), J('Big')); await page.waitForTimeout(400);
  const m = await page.locator('#main').boundingBox(), top0 = await page.evaluate(() => document.querySelector('#main').scrollTop);
  const dt = await page.evaluateHandle(() => new DataTransfer());
  for (let i = 0; i < 8; i++) { await page.dispatchEvent('#main', 'dragover', { dataTransfer: dt, clientX: m.x + 300, clientY: m.y + m.height - 8 }); await page.waitForTimeout(30); }
  ok(await page.evaluate(() => document.querySelector('#main').scrollTop) > top0 + 20, 'dragging near the bottom edge scrolls');
  await page.dispatchEvent('#main', 'dragleave', { dataTransfer: dt });

  // Preview pane: Alt+P shows the selected file itself
  await go(J('Pictures', 'Camera Roll'));
  await page.locator('#status').click(); await page.keyboard.press('Control+1'); await page.waitForTimeout(150);
  await page.locator('#main [data-id]').first().click(); await page.keyboard.press('Alt+p'); await page.waitForTimeout(200);
  ok(await page.locator('#pane.preview img').count() === 1, 'Alt+P previews the selected photo beside the list');
  await go(J('Documents')); await page.locator('#main [data-id] .nm', { hasText: 'ideas.md' }).click(); await page.waitForTimeout(300);
  ok(await page.locator('#pane.preview pre').count() === 1, 'and a text file as text');
  await page.keyboard.press('Alt+Shift+P'); await page.waitForTimeout(150);
  ok(await page.locator('#pane:not(.preview) dl').count() === 1, 'Alt+Shift+P is the Details pane');
  await page.keyboard.press('Alt+Shift+P');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'fx2: all passed';
}
