// Art in empty space: shapes and a line drawing that fits the place, never in the way.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S), J = (...p) => [U, ...p].join(S);
  const go = async p => { await page.evaluate(x => window.__lumi.go(x), p); await page.waitForTimeout(300); };
  const scene = () => page.evaluate(() => { const s = document.querySelector('#scene'); return s && !s.hidden && getComputedStyle(s).display !== 'none' ? s.dataset.k : null; });

  await go(J('Downloads'));
  ok(await scene() === 'downloads', `a short folder shows art in its empty space (${await scene()})`);
  ok(await page.evaluate(() => getComputedStyle(document.querySelector('#scene')).pointerEvents) === 'none', 'the art never takes clicks');
  const art = await page.locator('#scene').boundingBox(), last = await page.locator('#main [data-id]').last().boundingBox();
  ok(art.y >= last.y + last.height - 2, 'it sits below the files, not over them');
  await go(J('Pictures'));
  ok(await scene() === 'pictures', 'each place has its own drawing');
  await go(J('Music'));
  ok(await scene() === 'music', 'Music too');
  await page.evaluate(p => window.__lumi.go(p), J('Big')); await page.waitForTimeout(500);
  ok(await scene() === null, 'a full folder has no art (no empty space)');
  ok(await page.locator('#side .sideart').count() === 1, 'the sidebar has a small drawing in its spare space');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'art: all passed';
}
