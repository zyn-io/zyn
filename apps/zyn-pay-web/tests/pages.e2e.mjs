// Drives the built pages in a real browser. Run with `npm run test:pages` (not part of `npm test`).
// The node is faked with page.route; nothing leaves the machine.
import { createRequire } from 'node:module';
import { spawn, execSync } from 'node:child_process';
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';
import { dirname } from 'node:path';
import { identityOf } from '../src/account.js';

const root = dirname(dirname(fileURLToPath(import.meta.url)));
// playwright-core comes from apps/nap-connect's install.
const require = createRequire(new URL('../../nap-connect/', import.meta.url));
const { chromium } = require('playwright-core');
const PORT = 4179;
const BASE = `http://localhost:${PORT}`;
const ID = 'ab'.repeat(32);
const ADDR = 'utest1beneficiary';
const MINE = 'utest1grantorrefund';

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
  // the faked node: schedules by id, and every write it is sent
  const schedules = new Map();
  const frames = [];
  let intakeState = 'waiting';
  const statusAsks = [];
  await page.route('**/rpc/**', (r) => {
    const body = JSON.parse(r.request().postData());
    let result;
    if (body.method === 'zyn_paySchedules') result = String(body.ids).split(',').filter((i) => schedules.has(i)).map((i) => schedules.get(i));
    else if (body.method === 'zyn_payIntakeStatus') { statusAsks.push(body.intake); result = { state: intakeState, ...(intakeState === 'returned' ? { paid: false } : {}) }; }
    else if (body.method === 'zyn_status') result = { chain: 212, epoch: 5 };
    else if (body.method === 'zyn_submitSigned') {
      frames.push(body);
      for (const [k, v] of schedules) schedules.set(k, { ...v, state: 'cancelled', nextDue: null });
      result = { receipts: '[Applied]' };
    } else { intakes.push(body); result = { intake: ID, address: 'utest1fakepayaddress', payout: 'cd'.repeat(32) }; }
    r.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ jsonrpc: '2.0', id: body.id, result }) });
  });
  const cdp = await ctx.newCDPSession(page);
  await cdp.send('WebAuthn.enable');
  // One virtual authenticator at a time: `backup` sets the Backup Eligible flag (a synced password manager).
  const addAuthenticator = async ({ backup = true, verified = true } = {}) => (await cdp.send('WebAuthn.addVirtualAuthenticator', { options: { protocol: 'ctap2', transport: 'internal', hasResidentKey: true, hasUserVerification: true, isUserVerified: verified, automaticPresenceSimulation: true, defaultBackupEligibility: backup, defaultBackupState: backup } })).authenticatorId;
  let authenticatorId = await addAuthenticator({ verified: false });
  const fill = async (o) => { for (const [k, v] of Object.entries(o)) await page.fill('#' + k, v); };
  const visible = (sel) => page.isVisible(sel);

  // lock reaches the pay step
  await page.goto(`${BASE}/lock.html`);
  assert.equal(await visible('#schedule'), false);
  await fill({ amount: '1.5', when: '2030-01-01T10:00', payout: ADDR });
  // A lock's refund follows the beneficiary; the date is UTC and shown before Continue.
  assert.equal(await page.inputValue('#refund'), ADDR);
  assert.match(await page.textContent('label:has(#when)'), /^Unlock date \(UTC\)/);
  assert.equal(await page.textContent('#schedule'), 'Unlocks2030-01-01 10:00 UTC');
  await page.click('button[type=submit]');
  await page.waitForSelector('#pay:not([hidden])');
  assert.match(await page.getAttribute('#uri', 'href'), /^zcash:utest1fakepayaddress\?amount=1\.5$/);
  assert.match(await page.textContent('#link'), new RegExp(`/view\\.html#${ID}$`));
  assert.ok(await page.evaluate(() => { const c = document.getElementById('qr'); const d = c.getContext('2d').getImageData(0, 0, c.width, c.height).data; return d.some((v, i) => i % 4 === 0 && v < 100); }), 'QR drawn');
  assert.equal(await visible('#details'), false);
  assert.equal(intakes.length, 1);
  assert.equal(intakes[0].first_due, String(Date.UTC(2030, 0, 1, 10) / 1000), 'the date is read as UTC');
  assert.equal(intakes[0].refund_address, ADDR);

  // vesting: the refund address is the grantor's own, never the beneficiary's
  await page.goto(`${BASE}/vesting.html`);
  await fill({ amount: '0.04', releases: '4', when: '2030-01-31T10:00', payout: ADDR });
  assert.equal(await page.inputValue('#refund'), '');
  assert.match(await page.textContent('label:has(#refund)'), /^Your refund address/);
  assert.equal(await page.textContent('#schedule'), 'Releases4, monthlyFirst release2030-01-31 10:00 UTCSecond release2030-02-28 10:00 UTCLast release (end)2030-04-30 10:00 UTC');
  await page.click('button[type=submit]');
  assert.equal(await page.textContent('#err'), 'Add your refund address.');
  assert.equal(await visible('#pay'), false);
  assert.equal(intakes.length, 1);

  // too small a split: error on the details form, key step stays hidden, no passkey, no intake
  await page.goto(`${BASE}/vesting.html`);
  await fill({ amount: '0.02', releases: '4', when: '2030-01-01T10:00', payout: ADDR, refund: MINE });
  await page.check('#stoppable');
  await page.click('button[type=submit]');
  assert.equal(await page.textContent('#err'), 'Each release is at least 0.01 ZEC.');
  assert.equal(await visible('#key'), false);
  assert.equal(await visible('#details'), true);
  assert.equal((await cdp.send('WebAuthn.getCredentials', { authenticatorId })).credentials.length, 0);
  assert.equal(intakes.length, 1);

  // a passkey save that fails offers the words instead
  await fill({ amount: '0.04' });
  await page.click('button[type=submit]');
  assert.equal(await visible('#words-instead'), false);
  await page.click('#save-key');
  await page.waitForSelector('#words-instead:not([hidden])');
  assert.equal(await visible('#key-saved'), false);
  assert.equal(await page.isDisabled('#go'), true);
  await page.click('#words-instead');
  assert.equal(await visible('#key-words'), true);
  assert.equal(await page.locator('#word-list li').count(), 24);
  assert.equal(await page.isDisabled('#go-words'), true);
  await cdp.send('WebAuthn.removeVirtualAuthenticator', { authenticatorId });

  // a passkey that does not sync (no Backup Eligible flag): the words are required too
  authenticatorId = await addAuthenticator({ backup: false });
  await page.goto(`${BASE}/vesting.html`);
  await fill({ amount: '0.04', releases: '4', when: '2030-01-01T10:00', payout: ADDR, refund: MINE });
  await page.check('#stoppable');
  await page.click('button[type=submit]');
  await page.click('#save-key');
  await page.waitForSelector('#key-local:not([hidden])');
  assert.equal(await page.textContent('#key-local p'), 'This passkey stays on this device only. Write down the words too.');
  assert.equal(await visible('#words-box'), true);
  assert.equal(await page.locator('#word-list li').count(), 24);
  assert.equal(await page.isDisabled('#go'), true);
  await page.check('#wrote-words');
  assert.equal(await page.isDisabled('#go'), false);
  await page.uncheck('#wrote-words');
  assert.equal(await page.isDisabled('#go'), true);
  await cdp.send('WebAuthn.removeVirtualAuthenticator', { authenticatorId });

  // stoppable vesting: key step, back keeps the form, passkey saved, then pay
  authenticatorId = await addAuthenticator();
  await page.goto(`${BASE}/vesting.html`);
  await fill({ amount: '0.04', releases: '4', when: '2030-01-01T10:00', payout: ADDR, refund: MINE });
  await page.check('#stoppable');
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
  assert.equal(await visible('#key-local'), false, 'a synced passkey needs no words');
  const saved = (await cdp.send('WebAuthn.getCredentials', { authenticatorId })).credentials;
  assert.equal(saved.length, 1);
  // Saved under its own label: total, first release date, the hidden account's first 6 hex.
  const hiddenHex = [...identityOf(new Uint8Array(Buffer.from(saved[0].userHandle, 'base64'))).account].map((x) => x.toString(16).padStart(2, '0')).join('');
  if (saved[0].userName !== undefined) {
    assert.match(saved[0].userName, /^Stop key · 0\.04 ZEC vesting · 1 Jan 2030 · [0-9a-f]{6}$/);
    assert.ok(saved[0].userName.endsWith(hiddenHex.slice(0, 6)), saved[0].userName);
  } else {
    console.log('pages e2e: this Chrome does not report a passkey\'s user name; label checked in unit tests');
  }
  assert.equal(await visible('#words-box'), false);
  await page.click('#show-words');
  assert.equal(await page.locator('#word-list li').count(), 24);
  await page.click('#go');
  await page.waitForSelector('#pay:not([hidden])');
  assert.match(await page.textContent('#pay'), /Pay each lock in its own Zcash transaction\./);
  assert.equal(intakes.at(-1).stop, 'payer');
  assert.equal(intakes.at(-1).refund_address, MINE);
  assert.match(await page.textContent('#link'), new RegExp(`/view\\.html#${ID}$`));
  assert.deepEqual(await page.evaluate(() => [Object.keys(localStorage), Object.keys(sessionStorage)]), [[], []]);

  // lock details: the public vesting grant by link, stopped with the saved passkey
  const row = { id: ID, asset: 'aa', amount: '10000000000000000', every: { unit: 'days', count: 1 }, firstDue: 1900000000, nextDue: 1900000000, index: 0, remaining: 4, pot: '0', reference: '00', state: 'active', public: true, stop: 'payer', released: '0', exit: true };

  // not found yet: waiting, and it polls every 30 s until the payment confirms
  await page.clock.install();
  await page.goto(`${BASE}/view.html#${ID}`);
  await page.waitForSelector('#waiting:not([hidden])');
  assert.match(await page.textContent('#waiting'), /^Waiting for payment\. This page updates when the payment confirms\.$/);
  assert.equal(await visible('#found'), false);
  assert.equal(statusAsks.at(-1), ID, 'an unknown schedule asks where the intake stands');
  schedules.set(ID, row);
  await page.clock.fastForward(31000);
  await page.waitForSelector('#found:not([hidden])');
  assert.equal(await visible('#waiting'), false);
  assert.equal(await visible('#returned'), false);

  // a payment that set up nothing: sent back, said so, and polling stops
  schedules.delete(ID);
  intakeState = 'returned';
  await page.reload();
  await page.waitForSelector('#returned:not([hidden])');
  assert.equal(await page.textContent('#returned'), 'The payment did not set up this lock and was sent back to the refund address.');
  assert.equal(await visible('#waiting'), false);
  assert.equal(await visible('#found'), false);
  const asked = statusAsks.length;
  await page.clock.fastForward(95000);
  assert.equal(statusAsks.length, asked, 'no more polling once it was sent back');
  intakeState = 'waiting';

  // a schedule that is not public is never shown
  schedules.set(ID, { ...row, public: false });
  await page.reload();
  await page.waitForSelector('#waiting:not([hidden])');
  assert.equal(await visible('#found'), false);
  assert.ok(!(await page.textContent('body')).includes('0.01 ZEC'));

  // found: terms, ZynScan link with the id in the fragment, custody sentence
  schedules.set(ID, row);
  await page.reload();
  await page.waitForSelector('#found:not([hidden])');
  const text = await page.textContent('#rows');
  assert.match(text, /Amount0\.01 ZEC/);
  assert.match(text, /Releases0 of 4/);
  assert.match(text, /StateActive/);
  assert.equal(await page.getAttribute('#scan', 'href'), `https://zynscan.pages.dev/?network=testnet#/lock/${ID}`);
  assert.match(await page.textContent('#found'), /Zyn's threshold vault holds the ZEC until it is paid out\./);

  // Stop vesting asks for confirmation, then signs with the passkey
  assert.equal(await visible('#stop'), true);
  await page.click('#stop');
  assert.match(await page.textContent('#stop-panel'), /Unreleased ZEC goes to the refund address you gave\. This cannot be undone\./);
  assert.equal(frames.length, 0);
  await page.click('#stop-passkey');
  await page.waitForFunction(() => document.querySelector('#rows')?.textContent.includes('Stopped'));
  assert.equal(frames.length, 1);
  assert.equal(frames[0].method, 'zyn_submitSigned');
  const [cred] = (await cdp.send('WebAuthn.getCredentials', { authenticatorId })).credentials;
  const account = [...identityOf(new Uint8Array(Buffer.from(cred.userHandle, 'base64'))).account].map((x) => x.toString(16).padStart(2, '0')).join('');
  assert.ok(frames[0].frame.includes(account), 'the frame is signed for the passkey account');
  assert.equal(await visible('#stop'), false);
  assert.equal(await page.textContent('#err'), '');

  // a grant nobody can stop has no Stop control
  schedules.set(ID, { ...row, stop: 'nobody' });
  await page.reload();
  await page.waitForSelector('#found:not([hidden])');
  assert.equal(await visible('#stop'), false);
  assert.deepEqual(await page.evaluate(() => [Object.keys(localStorage), Object.keys(sessionStorage)]), [[], []]);

  assert.deepEqual(errors, []);
  console.log('pages e2e: ok');
} finally {
  await browser?.close();
  server.kill();
}
