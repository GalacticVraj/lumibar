// Previews: Word, Excel, PowerPoint, ZIP, CSV, notebooks and any text file, in the Preview pane
// and with Space. A file's own text never becomes part of the page.
async page => {
  const fails = [], ok = (c, m) => { if (!c) fails.push(m); };
  await page.evaluate(() => {
    const enc = new TextEncoder();
    // a ZIP with nothing compressed (what the page inflates is the browser's job)
    window.__zip = files => { const parts = [], dir = []; let at = 0; const u = (n, s) => { const b = new Uint8Array(s); for (let i = 0; i < s; i++) b[i] = n >> 8 * i & 255; return b; };
      for (const [n, t] of Object.entries(files)) { const N = enc.encode(n), D = enc.encode(t), sizes = [u(0, 4), u(D.length, 4), u(D.length, 4), u(N.length, 2), u(0, 2)];
        const l = [u(0x04034b50, 4), u(20, 2), u(0, 2), u(0, 2), u(0, 4), ...sizes, N, D]; dir.push(u(0x02014b50, 4), u(20, 2), u(20, 2), u(0, 2), u(0, 2), u(0, 4), ...sizes, u(0, 2), u(0, 2), u(0, 2), u(0, 4), u(at, 4), N); parts.push(...l); at += l.reduce((a, b) => a + b.length, 0); }
      const d = dir.reduce((a, b) => a + b.length, 0), k = Object.keys(files).length; return new Blob([...parts, ...dir, u(0x06054b50, 4), u(0, 4), u(k, 2), u(k, 2), u(d, 4), u(at, 4), u(0, 2)]); };
    window.__try = async (name, blob, tweak) => { const real = window.fetch, b = document.querySelector('#tt') || document.body.appendChild(Object.assign(document.createElement('div'), { id: 'tt', className: 'pvbody' }));
      window.fetch = u => Promise.resolve(u === 'data:,' ? new Response(null, { status: 204 }) : new Response(blob)); try { window.__lumi.fillPreview(b, { path: 'C:/x/' + name, name, ext: name.split('.').pop(), size: blob.size, modified: 1, ...tweak }, true, () => true);
        for (let i = 0; i < 200 && b.querySelector('.pvwait'); i++) await new Promise(r => setTimeout(r, 10)); } finally { window.fetch = real; } return { html: b.innerHTML, text: b.innerText }; };
  });
  const bad = '<img src=x onerror="window.__pwned=1">', esc = '&lt;img src=x onerror="window.__pwned=1"&gt;';
  const run = (name, files, tweak) => page.evaluate(([n, f, t]) => window.__try(n, typeof f === 'string' ? new Blob([f]) : window.__zip(f), t), [name, files, tweak || {}]);
  const rel = (...r) => `<Relationships xmlns="r">${r.map(([i, t, to]) => `<Relationship Id="${i}" Type="http://x/${t}" Target="${to}"/>`).join('')}</Relationships>`;

  let r = await run('a.docx', { 'word/document.xml': `<w:document xmlns:w="w"><w:body><w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Hello</w:t></w:r></w:p><w:p><w:r><w:rPr><w:b/><w:color w:val="FF0000"/></w:rPr><w:t>${esc}</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>cell</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>` });
  ok(/<h1[^>]*>Hello/.test(r.html) && /font-weight/.test(r.html) && /<td/.test(r.html), 'Word: heading, bold, table: ' + r.html.slice(0, 200));
  ok(r.text.includes(bad), 'Word: its text is only text');

  r = await run('a.xlsx', { 'xl/workbook.xml': `<workbook xmlns:r="r"><sheets><sheet name="One ${esc.replace(/"/g, '&quot;')}" r:id="r1"/><sheet name="Two" r:id="r2"/></sheets></workbook>`, 'xl/_rels/workbook.xml.rels': rel(['r1', 'worksheet', 'worksheets/s1.xml'], ['r2', 'worksheet', '/xl/worksheets/s2.xml']),
    'xl/sharedStrings.xml': `<sst><si><t>${esc}</t></si></sst>`, 'xl/styles.xml': '<styleSheet><cellXfs><xf numFmtId="0"/><xf numFmtId="14"/><xf numFmtId="9"/></cellXfs></styleSheet>',
    'xl/worksheets/s1.xml': '<worksheet><sheetData><row r="2"><c r="B2" t="s"><v>0</v></c><c r="C2" s="1"><v>45292</v></c><c r="D2" s="2"><v>0.25</v></c></row></sheetData></worksheet>', 'xl/worksheets/s2.xml': '<worksheet><sheetData><row r="1"><c r="A1"><v>7</v></c></row></sheetData></worksheet>' });
  ok(r.text.includes(bad) && r.text.includes('2024') && r.text.includes('25%'), 'Excel: text, a date, a percentage: ' + r.text.slice(0, 200));
  await page.locator('#tt [data-sheet="1"]').dispatchEvent('click'); ok(await page.locator('#tt section:not([hidden]) td', { hasText: '7' }).count() === 1, 'Excel: the second sheet');

  r = await run('a.pptx', { 'ppt/presentation.xml': '<p:presentation xmlns:p="p" xmlns:r="r"><p:sldIdLst><p:sldId r:id="r1"/></p:sldIdLst><p:sldSz cx="1000" cy="500"/></p:presentation>', 'ppt/_rels/presentation.xml.rels': rel(['r1', 'slide', 'slides/slide1.xml']),
    'ppt/slides/slide1.xml': `<p:sld xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree><p:sp><p:nvSpPr/><p:spPr><a:xfrm><a:off x="100" y="50"/><a:ext cx="500" cy="100"/></a:xfrm><a:solidFill><a:srgbClr val="00FF00"/></a:solidFill></p:spPr><p:txBody><a:bodyPr/><a:p><a:r><a:rPr sz="2400"/><a:t>${esc}</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>` });
  ok(/left:\s*10(\.0+)?%/.test(r.html) && /slide/.test(r.html) && r.text.includes(bad), 'PowerPoint: shapes in their place: ' + r.html.slice(0, 300));

  r = await run('a.zip', { 'docs/one.txt': 'x', [bad]: 'yy' }); ok(r.text.includes('docs/one.txt') && r.text.includes(bad), 'ZIP: what is inside');
  r = await run('a.csv', 'name,n\n"a, ""b""",2\n' + bad.replace(/"/g, '') + ',3'); ok(r.text.includes('a, "b"') && await page.locator('#tt tr').count() === 3, 'CSV: quoted commas');
  r = await run('a.ipynb', JSON.stringify({ cells: [{ cell_type: 'code', source: ['print(1)', bad], outputs: [{ text: ['1'] }, { data: { 'image/png': '"><script>' } }] }] })); ok(r.text.includes('print(1)') && r.text.includes(bad), 'notebook: code and output');
  r = await run('a.sim', 'plain words ' + bad); ok(/<pre/.test(r.html) && r.text.includes(bad), 'any text file shows as text');
  r = await run('old.doc', 'xx\0\0\u0001' + 'The old report has readable words in it ' + bad + '\0\0'); ok(r.text.includes('old report has readable words') && r.text.includes(bad), 'an old .doc shows its words: ' + r.text.slice(0, 200));
  r = await page.evaluate(async () => { const b = document.querySelector('#tt'); window.__lumi.fillPreview(b, { path: 'C:\\Users\\you\\Downloads', name: 'Downloads', dir: true }, true, () => true); await new Promise(r => setTimeout(r, 300)); return { text: b.innerText }; });
  ok(/items/.test(r.text) && r.text.includes('Lecture_07.pdf'), 'a folder shows what is in it: ' + r.text.slice(0, 200));
  r = await run('a.docx', 'not a zip'); ok(/can’t be previewed/.test(r.text), 'a broken file says so');
  r = await run('a.docx', 'x', { online_only: true }); ok(/cloud/.test(r.text), 'a cloud file is not downloaded');
  ok(await page.evaluate(() => !window.__pwned && !document.querySelector('#tt img[onerror]')), 'nothing in a file ever runs');
  await page.evaluate(() => document.querySelector('#tt').remove());
  // Details' columns shrink to fit beside the Preview pane
  await page.setViewportSize({ width: 1100, height: 700 }); await page.evaluate(() => window.__lumi.go('C:\\Users\\you\\Downloads')); await page.waitForTimeout(300); await page.keyboard.press('Alt+p'); await page.waitForTimeout(300);
  ok(await page.evaluate(() => { const c = document.querySelector('.hdr .c4').getBoundingClientRect(), m = document.querySelector('#main').getBoundingClientRect(); return c.right <= m.right + 1; }), 'the Size column fits beside the Preview pane'); await page.keyboard.press('Alt+p');
  if (fails.length) throw new Error(fails.join(' | '));
  return 'preview: all passed';
}
