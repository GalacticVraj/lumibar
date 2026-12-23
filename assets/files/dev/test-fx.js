// Feel: instant hover, wallpaper + time-of-day colours, drawings that sketch themselves,
// a Recycle Bin that bumps when something lands in it, drill-in between folders.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S), J = (...p) => [U, ...p].join(S);
  const go = async p => { await page.evaluate(x => window.__lumi.go(x), p); await page.waitForTimeout(60); };

  // Hover is instant: no transition on rows, tiles or buttons
  await go(J('Documents')); await page.waitForTimeout(200);
  const tr = await page.evaluate(() => ['#main .row', '#bar .cmd', '#sidelist .si'].map(s => getComputedStyle(document.querySelector(s)).transitionDuration));
  ok(tr.every(d => d === '0s'), `hover has no delay (${tr})`);

  // Colours from the wallpaper, shifted by the time of day
  const tod = await page.evaluate(() => document.documentElement.dataset.tod);
  ok(['morning', 'day', 'evening', 'night'].includes(tod), `a time-of-day mood (${tod})`);
  const p1 = await page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue('--p1').trim());
  ok(/hsl/.test(p1), `art colours come from the wallpaper (${p1})`);
  await page.evaluate(() => window.__lumi.setWall('#2e7d32')); await page.waitForTimeout(50);
  const p1g = await page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue('--p1').trim());
  ok(p1g !== p1, 'a different wallpaper gives different colours');

  // Home's header has a drawing for the time of day; drawings sketch themselves once
  await page.evaluate(() => window.__lumi.go('home')); await page.waitForTimeout(300);
  ok(await page.locator('#main .homehero svg.tod').count() === 1, 'Home has a time-of-day drawing');
  await go(J('Downloads')); await page.waitForTimeout(150);
  ok(await page.evaluate(() => document.querySelector('#scene').classList.contains('sketch')), 'a scene sketches itself the first time');
  await go(J('Music')); await go(J('Downloads')); await page.waitForTimeout(150);
  ok(!(await page.evaluate(() => document.querySelector('#scene').classList.contains('sketch'))), 'but only the first time');

  // Drill-in going into a folder, out going back
  await go(J('Documents'));
  await go(J('Documents', 'College'));
  ok(await page.evaluate(() => document.querySelector('#main').classList.contains('drill-in')), 'into a folder: drill in');
  await page.locator('#back').click(); await page.waitForTimeout(30);
  ok(await page.evaluate(() => document.querySelector('#main').classList.contains('drill-out')), 'back: drill out');

  // Deleting: the Recycle Bin bumps as it receives it
  await go(J('Desktop')); await page.waitForTimeout(200);
  await page.locator('#main [data-id] .nm', { hasText: 'todo.txt' }).click(); await page.keyboard.press('Delete'); await page.waitForTimeout(260);
  ok(await page.locator('#sidelist .si.bump').count() === 1, 'the Recycle Bin bumps');
  await page.locator('#toast button', { hasText: 'Undo' }).click(); await page.waitForTimeout(300);

  if (fails.length) throw new Error(fails.join(' | '));
  return 'fx: all passed';
}
