// Selection in Large icons, Tiles and Gallery: click, Ctrl, Shift, box from the gaps, arrows in 2D.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S);
  const sel = () => page.evaluate(() => [...window.__lumi.cur().sel]);
  const focus = () => page.evaluate(() => window.__lumi.cur().focus);
  const order = () => page.evaluate(() => window.__lumi.order());
  await page.evaluate(p => window.__lumi.go(p), [U, 'Pictures', 'Camera Roll'].join(S)); await page.waitForTimeout(400);

  for (const [view, cls] of [['grid', '.tile'], ['tiles', '.tl'], ['gallery', '.gal']]) {
    await page.locator('#status').click(); await page.keyboard.press('Escape');
    await page.locator(`[data-view="${view}"]`).click(); await page.waitForTimeout(250);
    const items = page.locator(`#main ${cls}[data-id]`);
    ok(await items.count() >= 6, `${view}: items drawn (${await items.count()})`);
    if (await items.count() < 6) continue;
    await items.nth(0).click();
    ok((await sel()).length === 1, `${view}: click selects one`);
    await items.nth(2).click({ modifiers: ['Control'] });
    ok((await sel()).length === 2, `${view}: Ctrl+click adds`);
    await items.nth(4).click({ modifiers: ['Shift'] });
    ok((await sel()).length === 3, `${view}: Shift+click selects the range from the last Ctrl+clicked (3)`);
    // arrows move in two dimensions
    await items.nth(0).click();
    const o = await order(), cols = await page.evaluate(() => { const t = [...document.querySelectorAll('#main [data-id]')]; const y0 = t[0].getBoundingClientRect().top; return t.filter(x => Math.abs(x.getBoundingClientRect().top - y0) < 2).length; });
    await page.keyboard.press('ArrowRight');
    ok(await focus() === o[1], `${view}: Right moves one item`);
    await page.keyboard.press('ArrowDown');
    ok(await focus() === o[Math.min(o.length - 1, 1 + cols)], `${view}: Down moves a whole row (${cols} across)`);
    // clicking empty space clears
    const m = await page.locator('#main').boundingBox();
    await page.mouse.click(m.x + m.width - 20, m.y + m.height - 20); await page.waitForTimeout(100);
    ok((await sel()).length === 0, `${view}: clicking empty space clears the selection`);
    // a box drawn from empty space selects what it touches
    const a = await items.nth(0).boundingBox(), b = await items.nth(1).boundingBox();
    await page.mouse.move(m.x + m.width - 20, m.y + m.height - 20); await page.mouse.down();
    await page.mouse.move(a.x + 10, a.y + 10, { steps: 8 }); await page.mouse.up(); await page.waitForTimeout(100);
    ok((await sel()).length >= 2, `${view}: a box from empty space selects (${(await sel()).length})`);
    // and a box can start in the gap between items
    await page.keyboard.press('Escape');
    const gx = (a.x + a.width + b.x) / 2, gy = a.y + 4;
    await page.mouse.move(gx, gy); await page.mouse.down(); await page.mouse.move(b.x + b.width - 5, b.y + b.height - 5, { steps: 6 }); await page.mouse.up(); await page.waitForTimeout(100);
    ok((await sel()).length >= 1, `${view}: a box can start in the gap between items (${(await sel()).length})`);
  }
  await page.locator('#status').click(); await page.keyboard.press('Control+1');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'select2: all passed';
}
