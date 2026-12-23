// The window's entrance, 3D edges while scrolling, a light that follows the pointer on hover.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S), J = (...p) => [U, ...p].join(S);

  // This PC opened while the window was still hidden: the entrance plays when it's shown
  await page.evaluate(() => window.__lumi.go('pc')); await page.waitForTimeout(1500);
  // Drawn while hidden, it waits at its first frame; it plays once the window is on screen
  const states = () => page.evaluate(() => [...document.querySelectorAll('#main .card.dv')].map(c => c.getAnimations().filter(a => a.animationName === 'popin').map(a => a.playState).join('+')));
  await page.evaluate(() => window.__lumi.onHost({ cmd: 'reveal' })); await page.waitForTimeout(40);
  let a0 = await states();
  ok(a0.length === 2 && a0.every(s => s === 'paused'), `drawn while hidden, the entrance waits (${a0})`);
  await page.evaluate(() => window.__lumi.onHost({ cmd: 'shown' })); await page.waitForTimeout(40);
  a0 = await states();
  ok(a0.length === 2 && a0.every(s => s === 'running'), `shown, it plays (${a0})`);
  // The catch-up reload after showing doesn't cut the power-on short
  await page.waitForTimeout(500);
  ok((await states()).every(s => s === 'running' || s === 'finished') && await page.locator('#main .cards.opening').count() === 1, 'the reload after showing leaves the opening alone');
  await page.waitForTimeout(1200);

  // Fast scrolling: the view pulls back to show more while you skim, then settles (one class
  // flip, no per-row work); rows carry no scroll animations
  await page.evaluate(p => window.__lumi.go(p), J('Big')); await page.waitForTimeout(400);
  const m = await page.locator('#main').boundingBox();
  ok(await page.evaluate(() => getComputedStyle(document.querySelector('#main .row')).animationName) === 'none', 'rows do nothing per frame while scrolling');
  await page.mouse.move(m.x + 300, m.y + 200);
  await page.mouse.wheel(0, 300); await page.waitForTimeout(150);
  ok(!(await page.evaluate(() => document.querySelector('#list').classList.contains('pull'))), 'an ordinary scroll stays put');
  await page.waitForTimeout(400);
  for (let i = 0; i < 6; i++) { await page.mouse.wheel(0, 1200); await page.waitForTimeout(16); }
  ok(await page.evaluate(() => document.querySelector('#list').classList.contains('pull')), 'flinging pulls the view back');
  await page.waitForTimeout(700);
  ok(!(await page.evaluate(() => document.querySelector('#list').classList.contains('pull'))), 'and it settles when you slow down');
  ok(await page.locator('#rail').count() === 0 && await page.locator('#scrub').count() === 0, 'no map, no bubble');

  // Scrolling past the top stretches the list a little, and it springs back
  await page.evaluate(() => { document.querySelector('#main').scrollTop = 0; }); await page.waitForTimeout(100);
  await page.mouse.move(m.x + 300, m.y + 200);
  for (let i = 0; i < 3; i++) { await page.mouse.wheel(0, -120); await page.waitForTimeout(16); }
  await page.waitForTimeout(30);
  const pull = await page.evaluate(() => parseFloat((document.querySelector('#list').style.translate || '0 0').split(' ')[1] || '0'));
  ok(pull > 8, `pulling past the top stretches the list (${pull})`);
  await page.waitForTimeout(900);
  const back = await page.evaluate(() => getComputedStyle(document.querySelector('#list')).translate);
  ok(back === 'none' || /^0px( 0px)?$/.test(back), `and it springs back (${back})`);

  // Dragging a file's icon drags the file (LumiBar's drag), never the icon picture
  const dragImg = await page.evaluate(() => { const img = document.querySelector('#main img'); const ev = new DragEvent('dragstart', { bubbles: true, cancelable: true }); (img || document.querySelector('#main [data-id]')).dispatchEvent(ev); return [ev.defaultPrevented, img ? getComputedStyle(img).webkitUserDrag : 'none']; });
  ok(dragImg[0] && dragImg[1] === 'none', `the page never starts its own drag (${dragImg})`);

  // Home: a recent file drags out like anywhere else
  await page.evaluate(() => window.__lumi.go('home')); await page.waitForTimeout(500);
  await page.evaluate(() => { window.__hostlog = []; });
  const dr = await page.locator('#main .drow[data-id]').first(), db = await dr.boundingBox(), did = await dr.getAttribute('data-id');
  await page.mouse.move(db.x + 40, db.y + db.height / 2); await page.mouse.down(); await page.mouse.move(db.x + 60, db.y + db.height / 2 + 10, { steps: 4 }); await page.mouse.up();
  const out = (await page.evaluate(() => window.__hostlog || [])).filter(m => m.cmd === 'dragout');
  ok(out.length === 1 && out[0].paths[0] === did, `dragging a file on Home drags it (${JSON.stringify(out)})`);

  // Hover: a soft light under the pointer, no delay
  await page.evaluate(p => window.__lumi.go(p), J('Documents')); await page.waitForTimeout(300);
  const row = page.locator('#main .row').nth(1), b = await row.boundingBox();
  await page.mouse.move(b.x + 120, b.y + 10); await page.waitForTimeout(60);
  const spot = await row.evaluate(el => [el.classList.contains('spot'), el.style.getPropertyValue('--mx'), getComputedStyle(el).backgroundImage]);
  ok(spot[0] && parseInt(spot[1]) > 100 && /radial-gradient/.test(spot[2]), `hover lights the row under the pointer (${spot})`);
  await page.mouse.move(b.x + 300, b.y + 10); await page.waitForTimeout(60);
  ok(parseInt(await row.evaluate(el => el.style.getPropertyValue('--mx'))) > 280, 'the light follows the pointer');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'fx3: all passed';
}
