// Drives the built pages in a real browser. Run with `npm run test:pages` (not part of `npm test`).
// The node is faked with page.route; nothing leaves the machine.
import { createRequire } from 'node:module';
import { spawn, execSync } from 'node:child_process';
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';
import { dirname } from 'node:path';
import { identityOf, wordsOf } from '../src/account.js';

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
  // the faked node: schedules by id, and every write it is sent. Its answers have the node's real
  // shapes (zyn-object-node.rs; checked in view.test.mjs): kept is { state: 'kept' }, zyn_payByPayer
  // is { ids }, and a public lock or grant row names its payer and planned releases.
  const schedules = new Map();
  const frames = [];
  let intakeState = 'waiting';
  const statusAsks = [];
  const byPayer = new Map();
  const byPayerAsks = [];
  let badIntake = false;
  await page.route('**/rpc/**', (r) => {
    const body = JSON.parse(r.request().postData());
    let result;
    if (body.method === 'zyn_paySchedules') result = String(body.ids).split(',').filter((i) => schedules.has(i)).map((i) => schedules.get(i));
    else if (body.method === 'zyn_payIntakeStatus') { statusAsks.push(body.intake); result = { state: intakeState, ...(intakeState === 'returned' ? { paid: false } : {}) }; }
    else if (body.method === 'zyn_status') result = { chain: 212, epoch: 5 };
    else if (body.method === 'zyn_payByPayer') { byPayerAsks.push(body.payer); result = { ids: byPayer.get(body.payer) || [] }; }
    else if (body.method === 'zyn_submitSigned') {
      frames.push(body);
      for (const [k, v] of schedules) schedules.set(k, { ...v, state: 'cancelled', nextDue: null });
      result = { receipts: '[Applied]' };
    } else { intakes.push(body); result = { intake: badIntake ? 'not-an-id' : ID, address: 'utest1fakepayaddress', payout: 'cd'.repeat(32) }; }
    // An intake answers slowly, as a real node can: long enough for a second click.
    const answer = () => r.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ jsonrpc: '2.0', id: body.id, result }) });
    if (body.method === 'zyn_payIntake') setTimeout(answer, 300); else answer();
  });
  await ctx.grantPermissions(['clipboard-read', 'clipboard-write'], { origin: BASE });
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
  assert.match(await page.textContent('label:has(#payout)'), /^Beneficiary unified address/);
  assert.match(await page.textContent('#details .notes'), /No one can stop a lock\. The ZEC cannot come back before the unlock date\./);
  // A node answering with something that is not an intake id: said so, nothing drawn
  badIntake = true;
  await page.click('button[type=submit]');
  await page.waitForFunction(() => document.querySelector('#err').textContent !== '');
  assert.equal(await page.textContent('#err'), 'The node gave an unexpected answer. Nothing was created on your side; try again.');
  assert.equal(await visible('#pay'), false);
  assert.equal(await page.textContent('#link'), '');
  assert.equal(await visible('#details'), true);
  badIntake = false;
  intakes = [];
  // A double click on Continue makes one intake.
  await page.dblclick('button[type=submit]');
  await page.waitForSelector('#pay:not([hidden])');
  // The lock link comes first; the QR, address and amount wait until it is saved.
  assert.match(await page.textContent('#pay'), /^\s*Lock link/);
  assert.match(await page.textContent('#link'), new RegExp(`/view\\.html#${ID}$`));
  for (const sel of ['#qr', '#address', '#pay-exact', '#uri', 'text=You can close this page.']) assert.equal(await visible(sel), false, sel);
  await page.check('#link-saved');
  for (const sel of ['#qr', '#address', '#pay-exact', '#uri', 'text=You can close this page.']) assert.equal(await visible(sel), true, sel);
  assert.equal(await page.textContent('#pay-exact'), 'Pay exactly 1.5 ZEC');
  assert.match(await page.textContent('#pay-now .notes'), /^Send exactly this amount in one transaction\. If you send less, all of it is sent back to the refund address \(the beneficiary, unless you changed it\) at once; anything over the amount is sent back there too\.$/);
  assert.equal(await page.textContent('#summary'), 'Amount1.5 ZECBeneficiaryutest1beneficiaryUnlocks2030-01-01 10:00 UTCStopNo one can stop it');
  await page.click('#copy-amount');
  assert.equal(await page.evaluate(() => navigator.clipboard.readText()), '1.5');
  assert.match(await page.getAttribute('#uri', 'href'), /^zcash:utest1fakepayaddress\?amount=1\.5$/);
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
  assert.equal(await page.textContent('#stop-note'), 'No one can stop this grant.');
  await page.check('#stoppable');
  assert.equal(await page.textContent('#stop-note'), 'You can stop it with the stop key; unreleased ZEC goes to your refund address.');
  await page.uncheck('#stoppable');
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
  // A double click asks for one passkey: no second prompt, no stale error.
  await page.evaluate(() => {
    const create = navigator.credentials.create.bind(navigator.credentials);
    window.creates = 0;
    navigator.credentials.create = (o) => { window.creates++; return create(o); };
  });
  await page.dblclick('#save-key');
  await page.waitForSelector('#key-saved:not([hidden])');
  assert.equal(await page.evaluate(() => window.creates), 1);
  assert.equal(await page.textContent('#err'), '');
  assert.equal(await visible('#words-instead'), false);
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
  const before = intakes.length;
  await page.dblclick('#go');
  await page.waitForSelector('#pay:not([hidden])');
  assert.equal(intakes.length, before + 1, 'one intake for a double click');
  assert.match(await page.textContent('#pay'), /Pay each grant in its own Zcash transaction\./);
  assert.equal(intakes.at(-1).stop, 'payer');
  assert.equal(intakes.at(-1).refund_address, MINE);
  // The grant link is the id alone. Copy link counts as saved.
  assert.match(await page.textContent('#pay'), /^\s*Grant link/);
  const grantLink = new RegExp(`/view\\.html#${ID}$`);
  assert.match(await page.textContent('#link'), grantLink);
  assert.equal(await visible('#qr'), false);
  await page.click('#copy-link');
  assert.match(await page.evaluate(() => navigator.clipboard.readText()), grantLink);
  assert.equal(await page.isChecked('#link-saved'), true);
  assert.equal(await visible('#qr'), true);
  assert.equal(await page.textContent('#pay-exact'), 'Pay exactly 0.04 ZEC');
  assert.match(await page.textContent('#pay-now .notes'), /^Send exactly this amount in one transaction\. If you send less, fewer releases are funded; what does not fill a release, and anything over the amount, is sent back to your refund address at once\.$/);
  assert.match(await page.textContent('#summary'), /Per release0\.01 ZEC.*StopGrantor can stop it$/);
  assert.deepEqual(await page.evaluate(() => [Object.keys(localStorage), Object.keys(sessionStorage)]), [[], []]);

  // lock details: the public vesting grant by link, stopped with the saved passkey
  const row = { id: ID, asset: 'aa', amount: '10000000000000000', every: { unit: 'days', count: 1 }, firstDue: 1900000000, nextDue: 1900000000, index: 0, remaining: 4, pot: '0', reference: '00', state: 'active', public: true, stop: 'payer', released: '0', exit: true, payer: hiddenHex, planned: 4 };
  // An old-style link whose `n` and `payer` were doctored: the page goes by the node's row only.
  const GRANT = `${ID}&n=10&payer=00000000`;

  // Find with stop key: the passkey's hidden account asks zyn_payByPayer, and the grant shows as a link
  await page.goto(`${BASE}/view.html`);
  await page.waitForSelector('#find:not([hidden])');
  assert.equal(await page.textContent('#err'), '');
  await page.click('#find-passkey');
  await page.waitForSelector('#find-none:not([hidden])');
  assert.equal(await page.textContent('#find-none'), 'No funded grants for this stop key.');
  assert.deepEqual(byPayerAsks, [hiddenHex]);
  byPayer.set(hiddenHex, [ID]);
  await page.click('#find-passkey');
  await page.waitForSelector('#find-list:not([hidden])');
  assert.equal(await visible('#find-none'), false);
  assert.equal(await page.getAttribute('#find-list a', 'href'), `view.html#${ID}`);
  // the words find it too
  await page.click('#find-use-words');
  await page.fill('#find-words', wordsOf(new Uint8Array(Buffer.from(saved[0].userHandle, 'base64'))));
  await page.click('#find-go');
  await page.waitForFunction(() => document.querySelectorAll('#find-list a').length === 1);
  assert.deepEqual(byPayerAsks, [hiddenHex, hiddenHex, hiddenHex]);
  assert.equal(frames.length, 0);

  // not found yet: waiting, and it polls every 30 s until the payment confirms
  await page.clock.install();
  await page.goto(`${BASE}/view.html#${GRANT}`);
  await page.waitForSelector('#waiting:not([hidden])');
  assert.equal(await visible('#find'), false);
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
  // Without a schedule the page cannot tell a lock from a grant.
  assert.equal(await page.textContent('#returned'), 'The payment did not set up this lock or grant and was sent back to the refund address.');
  assert.equal(await visible('#waiting'), false);
  assert.equal(await visible('#found'), false);
  const asked = statusAsks.length;
  await page.clock.fastForward(95000);
  assert.equal(statusAsks.length, asked, 'no more polling once it was sent back');

  // a payment below 0.001 ZEC: kept, said so, and polling stops
  intakeState = 'kept';
  await page.reload();
  await page.waitForSelector('#kept:not([hidden])');
  assert.equal(await page.textContent('#kept'), 'The payment was below 0.001 ZEC, too small to send back, and went to the team treasury.');
  assert.equal(await visible('#waiting'), false);
  const askedKept = statusAsks.length;
  await page.clock.fastForward(95000);
  assert.equal(statusAsks.length, askedKept, 'no more polling once it was kept');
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
  assert.match(text, /^Per release0\.01 ZECFirst release2030-03-17 17:46 UTCStepDailyLast release2030-03-20 17:46 UTCReleases0 of 4/);
  assert.match(text, /StateActive/);
  assert.match(text, /StopGrantor can stop it/);
  assert.equal(await page.textContent('h1'), 'Grant details');
  // Fully funded per the node's `planned`: the doctored `n=10` says nothing.
  assert.equal(await visible('#partial'), false);
  assert.equal(await page.getAttribute('#scan', 'href'), `https://zynscan.pages.dev/?network=testnet#/lock/${ID}`);
  assert.match(await page.textContent('#found'), /Zyn's threshold vault holds the ZEC until it is paid out\./);

  // Stop vesting asks for confirmation, then signs with the passkey
  assert.equal(await visible('#stop'), true);
  await page.click('#stop');
  assert.match(await page.textContent('#stop-panel'), /Unreleased ZEC goes to the refund address you gave\. This cannot be undone\./);
  assert.equal(frames.length, 0);
  // words that are not this grant's stop key: refused here, nothing signed or sent
  await page.click('#use-words');
  await page.fill('#words', wordsOf(new Uint8Array(32).fill(5)));
  await page.click('#stop-words');
  await page.waitForFunction(() => document.querySelector('#err').textContent !== '');
  assert.equal(await page.textContent('#err'), "These words are not this grant's stop key.");
  assert.equal(frames.length, 0);
  await page.click('#stop-passkey');
  await page.waitForFunction(() => document.querySelector('#rows')?.textContent.includes('Stopped'));
  // The stop is the end: no planned last release is shown.
  assert.match(await page.textContent('#rows'), /EndStopped/);
  assert.doesNotMatch(await page.textContent('#rows'), /Last release/);
  assert.equal(frames.length, 1);
  assert.equal(frames[0].method, 'zyn_submitSigned');
  const [cred] = (await cdp.send('WebAuthn.getCredentials', { authenticatorId })).credentials;
  const account = [...identityOf(new Uint8Array(Buffer.from(cred.userHandle, 'base64'))).account].map((x) => x.toString(16).padStart(2, '0')).join('');
  assert.ok(frames[0].frame.includes(account), 'the frame is signed for the passkey account');
  assert.equal(await visible('#stop'), false);
  assert.equal(await page.textContent('#err'), '');

  // paid for 2 of the 4 releases it was set up for: the rest was sent back
  schedules.set(ID, { ...row, remaining: 2 });
  await page.reload();
  await page.waitForSelector('#found:not([hidden])');
  assert.equal(await page.textContent('#partial'), 'Funded 2 of 4 releases; the rest was sent back.');
  assert.match(await page.textContent('#rows'), /Releases0 of 2/);
  // A node that does not hold the intake says planned: null, and then nothing is said.
  schedules.set(ID, { ...row, remaining: 2, planned: null });
  await page.reload();
  await page.waitForSelector('#found:not([hidden])');
  assert.equal(await visible('#partial'), false);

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
