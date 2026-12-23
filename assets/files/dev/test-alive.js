// The illustrations live: after drawing themselves in they keep breathing, drifting and twinkling,
// with colourful sparkles. Slow and small; still while you scroll, when the window is in the
// background, and for people who ask for reduced motion.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  const S = String.fromCharCode(92), U = ['C:', 'Users', 'you'].join(S), J = (...p) => [U, ...p].join(S);
  const go = async p => { await page.evaluate(x => window.__lumi.go(x), p); await page.waitForTimeout(1300); };
  const live = sel => page.evaluate(s => { const el = document.querySelector(s); if (!el) return null; return el.getAnimations({ subtree: true }).filter(a => a.effect.getTiming().iterations === Infinity).map(a => a.playState); }, sel);
  const running = a => a && a.length > 0 && a.every(s => s === 'running');

  await go(J('Downloads'));
  ok(running(await live('#scene')), `the place's art keeps moving after it draws itself (${await live('#scene')})`);
  ok(await page.locator('#scene .spark > *').count() >= 3, 'sparkles in the art');
  const parts = await page.evaluate(() => new Set(document.querySelector('#scene').getAnimations({ subtree: true }).map(a => a.animationName)).size);
  ok(parts >= 4, `several kinds of motion, not one wobble (${parts})`);

  // still while scrolling
  await page.evaluate(() => document.querySelector('#main').dispatchEvent(new Event('scroll')));
  ok((await live('#scene')).every(s => s === 'paused'), 'still while you scroll');
  await page.waitForTimeout(500);
  ok(running(await live('#scene')), 'moves again once scrolling stops');

  // still when the window is in the background
  await page.evaluate(() => window.dispatchEvent(new Event('blur')));
  ok((await live('#scene')).every(s => s === 'paused'), 'still in the background');
  await page.evaluate(() => window.dispatchEvent(new Event('focus')));
  ok(running(await live('#scene')), 'moves again when you come back');

  // empty states and Home's hour drawing live too
  await go('bin');
  ok(await page.locator('#main svg.ill').count() === 1, 'empty Recycle Bin has its drawing');
  ok(running(await live('#main svg.ill')), 'the empty-state drawing moves');
  ok(await page.locator('#main svg.ill .spark > *').count() >= 2, 'with sparkles');
  await go('home');
  ok(running(await live('#main .homehero')), 'Home\'s hour drawing and bloom move');
  ok(running(await live('#side .sideart')), 'the sidebar drawing moves');

  // reduced motion: nothing loops
  await page.emulateMedia({ reducedMotion: 'reduce' }); await page.waitForTimeout(100);
  ok(((await live('#main .homehero')) || []).length === 0, 'reduced motion: still');
  await page.emulateMedia({ reducedMotion: 'no-preference' });

  if (fails.length) throw new Error(fails.join(' | '));
  return 'alive: all passed';
}
