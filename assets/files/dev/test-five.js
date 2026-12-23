// Delights: the hour's creatures and light, moments (files fly into the bin, confetti for a big
// copy and an emptied bin), folders that show what's inside, and a colour per kind of file.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S), J = (...p) => [U, ...p].join(S);
  const go = async p => { await page.evaluate(x => window.__lumi.go(x), p); await page.waitForTimeout(500); };
  const view = async v => { await page.locator(`#views [data-view="${v}"]`).click(); await page.waitForTimeout(400); };
  const item = n => page.locator(`#main [data-id$="${n}"]`).first();

  // 1. the hour: creatures in the art and a light over the window
  const tod = await page.evaluate(() => document.documentElement.dataset.tod);
  await go(J('Downloads')); await page.waitForTimeout(800);
  ok(await page.locator(`#scene .critters.${tod} > *`).count() >= 2, `the hour's creatures in a folder's art (${tod})`);
  ok(await page.evaluate(() => getComputedStyle(document.querySelector('#mainwrap'), '::before').backgroundImage.includes('gradient')), 'the hour\'s light over the window');
  await go('home'); await page.waitForTimeout(400);
  ok(await page.locator(`.homehero .critters.${tod} > *`).count() >= 2, 'and on Home');

  // 4. a colour per kind of file
  await go(J('Downloads')); await view('details');
  const chip = item('Lecture_07.pdf').locator('.kc');
  ok(await chip.count() === 1 && (await chip.innerText()).trim() === 'PDF', 'a PDF wears its kind\'s chip in Details');
  ok(await chip.evaluate(el => getComputedStyle(el).getPropertyValue('--kc').trim(), null, { timeout: 2000 }).catch(() => '') === '#3b82f6', 'in the documents colour');
  ok(await item('recording.mp4').locator('.kc').evaluate(el => getComputedStyle(el).getPropertyValue('--kc').trim(), null, { timeout: 2000 }).catch(() => '') === '#8b5cf6', 'videos in theirs');
  await view('grid');
  ok(await page.locator('#main .tile .kc').count() >= 3, 'chips on the icons too');

  // 3. folders show what's inside
  await go(J('Pictures')); await view('grid'); await page.waitForTimeout(400);
  const cam = item('Camera Roll');
  ok(await cam.count() && await cam.locator('.fk.k-image').count() === 1, 'a photo folder wears the photos colour');
  ok(await cam.locator('.fpv img').count() === 2, 'and shows two of its photos');
  await view('details');
  ok(await item('Camera Roll').locator('.fk.k-image').count() === 1, 'the colour shows in Details too');

  // 2. moments: files fly into the Recycle Bin
  await go(J('Desktop')); await view('details');
  await item('todo.txt').click(); await page.keyboard.press('Delete'); await page.waitForTimeout(60);
  ok(await page.locator('.ghost').count() >= 1, 'a deleted file flies to the Recycle Bin');
  await page.waitForTimeout(1000);
  ok(await page.locator('.ghost').count() === 0, 'and lands');
  // a big copy finishing pops confetti
  await go(J('Videos')); await item('trip.mp4').click(); await page.keyboard.press('Control+c');
  await go(J('Downloads')); await page.locator('#main').click({ position: { x: 600, y: 500 } }); await page.keyboard.press('Control+v'); await page.waitForTimeout(150);
  ok(await page.locator('.confetti').count() >= 1, 'a big copy finishing pops confetti');
  await page.waitForTimeout(1800);
  ok(await page.locator('.confetti').count() === 0, 'which clears itself');
  await go('bin'); await page.locator('#bar [data-act="emptybin"]').click(); await page.waitForTimeout(200);
  ok(await page.locator('.confetti').count() >= 1, 'emptying the bin pops confetti');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'five: all passed';
}
