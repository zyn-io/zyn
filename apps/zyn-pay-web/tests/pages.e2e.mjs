// Drives the built pages in a real browser. Run with `npm run test:pages` (not part of `npm test`).
// The node is faked with page.route; nothing leaves the machine.
import { createRequire } from 'node:module';
import { spawn, execSync } from 'node:child_process';
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';
import { dirname } from 'node:path';

const root = dirname(dirname(fileURLToPath(import.meta.url)));
const require = createRequire('/Users/tobiasd/Downloads/zyn/apps/nap-connect/');
const { chromium } = require('playwright-core');
const PORT = 4179;
const BASE = `http://localhost:${PORT}`;
const ID = 'ab'.repeat(32);
const ADDR = 'utest1beneficiary';

execSync('npx vite build', { cwd: root, stdio: 'ignore' });
const server = spawn('npx', ['vite', 'preview', '--port', String(PORT), '--strictPort'], { cwd: root, stdio: 'ignore' });
const up = async () => { for (let i = 0; i < 60; i++) { try { await fetch(BASE); return; } catch { await new Promise((r) => setTimeout(r, 250)); } } throw new Error('preview did not start'); };

let browser;
try {
  await up();
  browser = await chromium.launch();
  const ctx = await browser.newContext({ viewport: { width: 360, height: 900 } });
  const page = await ctx.newPage();
  const errors = [];
  page.on('pageerror', (e) => errors.push(e.message));
  let intakes = [];
  await page.route('**/*', (r) => (r.request().url().startsWith(BASE) ? r.fallback() : r.abort()));
  await page.route('**/rpc/**', (r) => {
    const body = JSON.parse(r.request().postData());
    intakes.push(body);
    r.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ jsonrpc: '2.0', id: body.id, result: { intake: ID, address: 'utest1fakepayaddress', payout: 'cd'.repeat(32) } }) });
  });
  const cdp = await ctx.newCDPSession(page);
  await cdp.send('WebAuthn.enable');
  const { authenticatorId } = await cdp.send('WebAuthn.addVirtualAuthenticator', { options: { protocol: 'ctap2', transport: 'internal', hasResidentKey: true, hasUserVerification: true, isUserVerified: true, automaticPresenceSimulation: true } });
  const fill = async (o) => { for (const [k, v] of Object.entries(o)) await page.fill('#' + k, v); };
  const visible = (sel) => page.isVisible(sel);

  // lock reaches the pay step
  await page.goto(`${BASE}/lock.html`);
  await fill({ amount: '1.5', when: '2030-01-01T10:00', payout: ADDR });
  await page.click('button[type=submit]');
  await page.waitForSelector('#pay:not([hidden])');
  assert.match(await page.getAttribute('#uri', 'href'), /^zcash:utest1fakepayaddress\?amount=1\.5$/);
  assert.match(await page.textContent('#link'), new RegExp(`/view\\.html#${ID}$`));
  assert.ok(await page.evaluate(() => { const c = document.getElementById('qr'); const d = c.getContext('2d').getImageData(0, 0, c.width, c.height).data; return d.some((v, i) => i % 4 === 0 && v < 100); }), 'QR drawn');
  assert.equal(await visible('#details'), false);
  assert.equal(intakes.length, 1);

  // too small a split: error on the details form, key step stays hidden, no passkey, no intake
  await page.goto(`${BASE}/vesting.html`);
  await fill({ amount: '0.02', releases: '4', when: '2030-01-01T10:00', payout: ADDR });
  await page.check('#stoppable');
  await page.click('button[type=submit]');
  assert.equal(await page.textContent('#err'), 'Each release is at least 0.01 ZEC.');
  assert.equal(await visible('#key'), false);
  assert.equal(await visible('#details'), true);
  assert.equal((await cdp.send('WebAuthn.getCredentials', { authenticatorId })).credentials.length, 0);
  assert.equal(intakes.length, 1);

  // stoppable vesting: key step, back keeps the form, passkey saved, then pay
  await fill({ amount: '0.04' });
  await page.click('button[type=submit]');
  assert.equal(await visible('#key'), true);
  assert.equal(await page.isDisabled('#go'), true);
  await page.click('#back');
  assert.equal(await visible('#details'), true);
  assert.equal(await page.inputValue('#amount'), '0.04');
  assert.equal(await page.inputValue('#payout'), ADDR);
  await page.click('button[type=submit]');
  await page.click('#save-key');
  await page.waitForSelector('#key-saved:not([hidden])');
  assert.equal((await cdp.send('WebAuthn.getCredentials', { authenticatorId })).credentials.length, 1);
  assert.equal(await visible('#words-box'), false);
  await page.click('#show-words');
  assert.equal(await page.locator('#word-list li').count(), 24);
  await page.click('#go');
  await page.waitForSelector('#pay:not([hidden])');
  assert.equal(intakes.at(-1).stop, 'payer');
  assert.match(await page.textContent('#link'), new RegExp(`/view\\.html#${ID}$`));
  assert.deepEqual(await page.evaluate(() => [Object.keys(localStorage), Object.keys(sessionStorage)]), [[], []]);

  assert.deepEqual(errors, []);
  console.log('pages e2e: ok');
} finally {
  await browser?.close();
  server.kill();
}
