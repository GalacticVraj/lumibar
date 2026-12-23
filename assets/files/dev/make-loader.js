// Builds a playwright-cli run-code script that loads the Lumi Files page with sample data.
// playwright-cli can't open file:// pages or read files, so the page is embedded.
//   node assets/files/dev/make-loader.js <out.js> [big] [dark|light]
//   playwright-cli --raw run-code --filename=<out.js>
const fs = require('fs'), path = require('path');
const [out, big = '0', scheme = 'dark'] = process.argv.slice(2);
const html = fs.readFileSync(path.join(__dirname, '..', 'index.html'), 'utf8').replace('<head>', `<head><script>window.__LUMI_MOCK = { big: ${Number(big)} }; try { localStorage.removeItem('lumi-views'); localStorage.removeItem('lumi-mode'); localStorage.removeItem('lumi-cols'); } catch (e) {}</script>`);
fs.writeFileSync(out, `async page => {
  await page.emulateMedia({ colorScheme: ${JSON.stringify(scheme)} });
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.setContent(${JSON.stringify(html)});
  await page.waitForFunction(() => window.__lumi, null, { timeout: 5000 });
  return 'loaded';
}`);
