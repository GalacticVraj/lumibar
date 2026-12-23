// Opening the window: two comets race round the window's edge from the top middle, drawing a
// glowing line, and meet at the bottom in a spark; the inner lines draw in; the window's parts
// come in one after another; on This PC the drives bounce in with sparkles. Ends clean, smooth.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const host = m => page.evaluate(x => window.__lumi.onHost(x), m);
  const names = sel => page.evaluate(s => [...document.querySelectorAll(s)].flatMap(el => el.getAnimations().map(a => a.animationName)), sel);
  const clean = () => page.evaluate(() => !document.documentElement.classList.contains('popping') && !document.documentElement.classList.contains('pop') && getComputedStyle(document.querySelector('#edgefx')).display === 'none' && [...document.querySelectorAll('#tabs,#top,#bar,#side,#mainwrap')].every(c => getComputedStyle(c).opacity === '1' && c.getAnimations().length === 0));

  // opened from the desktop: drawn while hidden, then shown
  await page.evaluate(() => window.__lumi.go('pc')); await page.waitForTimeout(400);
  await host({ cmd: 'hidden' });
  await host({ cmd: 'open', path: 'pc' }); await host({ cmd: 'reveal' }); await page.waitForTimeout(80);
  ok(await page.evaluate(() => document.documentElement.classList.contains('popping') && [...document.querySelectorAll('#tabs,#top,#bar,#side,#mainwrap')].every(c => getComputedStyle(c).opacity === '0')), 'the inside waits hidden while the window appears');
  await host({ cmd: 'shown' }); await page.waitForTimeout(40);
  ok(await page.locator('#edgefx .e').count() >= 2, 'the window\'s edge, both ways round');
  ok(await page.locator('#edgefx .i').count() >= 2, 'and its inner lines');
  ok((await names('#edgefx path')).filter(n => n === 'edgedraw').length >= 4, `the lines draw themselves (${await names('#edgefx path')})`);
  ok(await page.locator('#edgefx .comet').count() === 2, 'two comets lead the lines');
  ok((await names('#edgefx .comet')).filter(n => n === 'comet').length === 2, 'racing round');
  ok((await names('#edgefx .meet, #edgefx .mspark')).length >= 4, 'meeting in a spark');
  const parts = await names('#tabs,#top,#bar,#side,#mainwrap');
  ok(['intop', 'inside', 'inmain'].every(n => parts.includes(n)), `the window's parts come in (${parts})`);
  const cards = await names('#main .card.dv');
  ok(cards.filter(n => n === 'popin').length === 2, `drives bounce in (${cards})`);
  ok(await page.locator('#main .card.dv .cspark').count() >= 4, 'with sparkles');
  const order = await page.evaluate(() => { const d = a => a.effect.getTiming().delay; const all = document.getAnimations(); const e = all.find(a => a.animationName === 'edgedraw'), c = all.find(a => a.animationName === 'inmain'), p = all.find(a => a.animationName === 'popin'); return [d(e), d(c), d(p)]; });
  ok(order[0] < order[1] && order[1] < order[2], `edge first, then the inside, then the drives (${order})`);

  // smooth: frame times while it plays
  const worst = await page.evaluate(() => new Promise(res => { let last = performance.now(), w = 0, n = 0; const t0 = last;
    const f = t => { if (n++) w = Math.max(w, t - last); last = t; if (t - t0 < 1000) requestAnimationFrame(f); else res(w); }; requestAnimationFrame(f); }));
  ok(worst < 50, `smooth (slowest frame ${Math.round(worst)} ms)`);

  await page.waitForTimeout(1300);
  ok(await clean(), 'ends clean: lines gone, everything shown');
  ok(await page.locator('#main .cspark').count() === 0, 'sparkles cleared');

  // a folder opened from the desktop draws its edge too
  await host({ cmd: 'hidden' }); await host({ cmd: 'reveal' }); await page.waitForTimeout(60); await host({ cmd: 'shown' }); await page.waitForTimeout(40);
  ok((await names('#edgefx path')).includes('edgedraw'), 'every opening draws its edge');
  await page.waitForTimeout(2000);

  // without the host saying "shown" (it never does in a plain browser), it still opens
  await host({ cmd: 'reveal' }); await page.waitForTimeout(3500);
  ok(await clean(), 'opens anyway without "shown"');

  if (fails.length) throw new Error(fails.join(' | '));
  return 'pop: all passed';
}
