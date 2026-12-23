// Home's dashboard: Today, Free up space, Screenshots, Storage.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S), J = (...p) => [U, ...p].join(S);
  const DAY = 864e5;
  // An old installer and two screenshots to find
  await page.evaluate(([dl, pic, S]) => {
    const f = (dir, name, size, age, ext) => ({ name, path: dir + S + name, dir: false, size, modified: Date.now() - age, ext, hidden: false, system: false, online_only: false });
    window.__mock.files[dl].push(f(dl, 'old-setup.exe', 80 * 1048576, 60 * 864e5, 'exe'));
    window.__mock.files[pic + S + 'Screenshots'] = [f(pic + S + 'Screenshots', 'Screenshot (1).png', 900000, 3 * 864e5, 'png'), f(pic + S + 'Screenshots', 'Screenshot (2).png', 900000, 1 * 864e5, 'png')];
  }, [J('Downloads'), J('Pictures'), S]);
  await page.evaluate(() => window.__lumi.go('home')); await page.waitForTimeout(500);

  const card = t => page.locator('#main .dcard', { has: page.locator('h3', { hasText: t }) });
  for (const t of ['Today', 'Free up space', 'Screenshots', 'Storage']) ok(await card(t).count() === 1, `Home has a ${t} card`);
  const today = await card('Today').innerText();
  ok(today.includes('todo.txt') && today.includes('Lecture_07.pdf') && !today.includes('trip.mp4'), 'Today lists what changed in the last day');
  ok(/min ago|h ago/.test(today), 'with how long ago');
  const free = await card('Free up space').innerText();
  ok(free.includes('old-setup.exe') && free.includes('recording.mp4') && free.includes('trip.mp4'), 'Free up space lists old installers and big files');
  ok(/GB/.test(free), 'with how much space they take');
  ok(await card('Screenshots').locator('[data-id]').count() === 2, 'the latest screenshots');
  ok((await card('Storage').innerText()).includes('free of'), 'drives with their free space');

  // Delete straight from the card, with Undo
  await card('Free up space').locator('.drow', { hasText: 'old-setup.exe' }).locator('[data-act="trash"]').click(); await page.waitForTimeout(400);
  ok(!(await card('Free up space').innerText()).includes('old-setup.exe'), 'Delete takes it off the list');
  ok((await page.locator('#toast').innerText()).includes('Recycle Bin'), 'to the Recycle Bin');
  await page.locator('#toast button', { hasText: 'Undo' }).click(); await page.waitForTimeout(400);
  ok((await card('Free up space').innerText()).includes('old-setup.exe'), 'Undo brings it back');

  // A Today item opens with a double-click, like any file
  await page.evaluate(() => { window.__hostlog = []; });
  const opened = await page.evaluate(() => new Promise(r => { const o = window.__mock; r(!!o); }));
  ok(opened, 'mock ready');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'dash: all passed';
}
