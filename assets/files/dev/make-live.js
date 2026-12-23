// Live test against the real API (a dev server: cargo test --bin LumiBar -- --ignored files::api::tests::dev_server).
// Makes a scratch folder in %TEMP%, starts a helper that adds a file after 7 s and deletes the
// folder after 15 s, and writes a run-code script for test-live.js.
//   node assets/files/dev/make-live.js <out.js> && playwright-cli --raw run-code --filename=<out.js>
const fs = require('fs'), path = require('path'), { spawn } = require('child_process');
const [out] = process.argv.slice(2);
const url = fs.readFileSync(path.join(process.env.APPDATA, 'LumiBar', 'files.url'), 'utf8').trim();
const dir = path.join(process.env.TEMP, 'lumifiles-live');
fs.rmSync(dir, { recursive: true, force: true });
fs.mkdirSync(path.join(dir, 'n1'), { recursive: true });
fs.mkdirSync(path.join(dir, 'n2', 'n3'), { recursive: true });
fs.writeFileSync(path.join(dir, 'a.txt'), 'hello from the live test');
fs.writeFileSync(path.join(dir, 'n1', 'needle-1.txt'), '1');
fs.writeFileSync(path.join(dir, 'n2', 'n3', 'needle-2.txt'), '2');
fs.writeFileSync(path.join(dir, 'needle-3.md'), '3');
// 1 s of silence as 16-bit mono WAV: something <audio> can load.
const rate = 8000, n = rate, wav = Buffer.alloc(44 + n * 2);
wav.write('RIFF', 0); wav.writeUInt32LE(36 + n * 2, 4); wav.write('WAVEfmt ', 8); wav.writeUInt32LE(16, 16); wav.writeUInt16LE(1, 20); wav.writeUInt16LE(1, 22);
wav.writeUInt32LE(rate, 24); wav.writeUInt32LE(rate * 2, 28); wav.writeUInt16LE(2, 32); wav.writeUInt16LE(16, 34); wav.write('data', 36); wav.writeUInt32LE(n * 2, 40);
fs.writeFileSync(path.join(dir, 'tone.wav'), wav);
const helper = `setTimeout(() => require('fs').writeFileSync(${JSON.stringify(path.join(dir, 'new.txt'))}, 'x'), 7000);
setTimeout(() => require('fs').rmSync(${JSON.stringify(dir)}, { recursive: true, force: true }), 15000);`;
spawn(process.execPath, ['-e', helper], { detached: true, stdio: 'ignore' }).unref();
const test = fs.readFileSync(path.join(__dirname, 'test-live.js'), 'utf8');
fs.writeFileSync(out, `async page => (${test})(page, ${JSON.stringify({ url, dir, parent: path.dirname(dir) })})`);
