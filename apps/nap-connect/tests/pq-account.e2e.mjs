// Nap's post-quantum account (§200.5–200.9), end to end on testnet 212:
// nothing about it on mainnet; on testnet a fresh wallet opens one (its first
// intent, Bonsai-signed in the page's Zcash core, publishes its viewing key)
// and shows its account ID. With PHRASE_FILE (a funded testnet wallet) it
// also moves a coin in from the main account, then sends part of it back
// from the post-quantum account — the Bonsai path for an ordinary spend.
//
//   NAP=http://localhost:4179 (wrangler pages dev dist in apps/nap-web, with
//     --binding ZYN_RPC_URL=https://zyn-rpc.cavebro.win)
//   [PHRASE_FILE=<funded testnet wallet>] [COIN=SOL.zy] node tests/pq-account.e2e.mjs
import { chromium } from 'playwright-core';
import { readFileSync } from 'node:fs';
import { homedir } from 'node:os';

const NAP = process.env.NAP || 'http://localhost:4179';
const WORDS = process.env.PHRASE_FILE ? readFileSync(process.env.PHRASE_FILE, 'utf8').trim() : '';
const COIN = process.env.COIN || 'SOL.zy';
const CHROMIUM = process.env.CHROMIUM || `${homedir()}/Library/Caches/ms-playwright/chromium-1243/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing`;
const S = process.env.SHOTS || '/tmp';
const ok = (c, w) => { console.log(`${c ? 'PASS' : 'FAIL'}  ${w}`); if (!c) process.exitCode = 1; };
const b = await chromium.launch({ executablePath: CHROMIUM, headless: true });
const errors = [];

async function open(net) {
  const ctx = await b.newContext({ viewport: { width: 1280, height: 900 } });
  const p = await ctx.newPage();
  p.on('pageerror', (e) => errors.push(e.message));
  await p.goto(`${NAP}/`, { waitUntil: 'networkidle' });
  const pick = (await p.$$eval('#network-pick option', (os) => os.map((o) => [o.value, o.textContent]))).find(([, x]) => new RegExp(net, 'i').test(x));
  if (pick) { await p.selectOption('#network-pick', pick[0]); await p.waitForTimeout(800); }
  return { ctx, p };
}
const noticeOf = async (p) => (await p.textContent('#notice').catch(() => '')).trim();
const waitNotice = async (p, re, ms = 120_000) => p.waitForFunction((src) => new RegExp(src).test(document.querySelector('#notice')?.textContent || ''), re.source, { timeout: ms }).then(() => true, () => false);
const view = async (p, v) => { await p.click(`.rail [data-view-go="${v}"]`); await p.waitForTimeout(300); };
const pqError = async (p) => (await p.textContent('#pq-card .error').catch(() => '') || '').trim();

async function create(p) {
  await p.click('[data-mode="create"]');
  await p.check('#ack');
  await p.click('#create-form button[type=submit]');
  await p.waitForSelector('#zec-mini', { timeout: 60_000 });
}

/// Open the post-quantum account in the Apps view; returns its ID.
async function openPq(p, who) {
  await view(p, 'apps');
  await p.waitForSelector('#pq-open, #pq-id', { timeout: 60_000 });
  if (await p.$('#pq-open')) {
    const t0 = Date.now();
    await p.click('#pq-open');
    await p.waitForFunction(() => document.querySelector('#pq-id') || document.querySelector('#pq-card .error'), null, { timeout: 120_000 }).catch(() => {});
    console.log(`#  ${who}: opened in ${Date.now() - t0} ms`);
  }
  const id = (await p.textContent('#pq-id').catch(() => '') || '').trim();
  ok(/^[0-9a-f]{64}$/.test(id), `${who}: the post-quantum account ID shows: ${id.slice(0, 10)}…${(await pqError(p)) ? ` (${await pqError(p)})` : ''}`);
  return id;
}

// ---- Mainnet shows nothing; testnet offers it ------------------------------
{
  const { ctx, p } = await open('mainnet');
  await create(p);
  await view(p, 'apps');
  ok(await p.isVisible('#account code'), 'mainnet: the Apps view is open');
  ok(!(await p.$('#pq-account')), 'mainnet: no post-quantum account anywhere');
  ok(!/post-quantum account/i.test(await p.textContent('[data-view="apps"]')), 'mainnet: no copy about it either');

  await p.selectOption('#network-pick', (await p.$$eval('#network-pick option', (os) => os.map((o) => [o.value, o.textContent]))).find(([, x]) => /testnet/i.test(x))[0]);
  await p.waitForTimeout(1000);
  await p.waitForSelector('#zec-mini', { state: 'attached', timeout: 60_000 });
  await view(p, 'apps');
  ok(await p.isVisible('#pq-account h2'), 'testnet: a "Post-quantum account" section');
  ok((await p.textContent('#pq-account h2')).trim() === 'Post-quantum account', 'its heading is the plain label');
  ok(/Testnet only\./.test(await p.textContent('#pq-card')), 'the testnet-only line is inline');
  ok(await p.isVisible('#pq-card .tip'), 'the explanation sits behind the "i"');
  ok(await p.isVisible('#pq-open'), 'testnet: Open post-quantum account');

  // A throwaway wallet's account, registered live on 212.
  const main = (await p.textContent('#account code')).trim();
  const id = await openPq(p, 'fresh wallet');
  ok(id !== main, 'its own account ID, not the main one');
  ok(await waitNotice(p, /Post-quantum account open/, 10_000), `notice: ${await noticeOf(p)}`);
  ok(/Nothing here yet/.test(await p.textContent('#pq-card')), 'an empty account says so');
  await p.screenshot({ path: `${S}/pq-account-open.png`, fullPage: false });

  // Read again after a reload of the view: the chain knows it, no second Register.
  await p.waitForSelector('#refresh:not([disabled])', { timeout: 120_000 });
  await p.click('#refresh');
  await p.waitForSelector('#refresh:not([disabled])', { timeout: 120_000 });
  await p.waitForTimeout(3000);
  ok((await p.textContent('#pq-id').catch(() => '')).trim() === id, 'still open after a refresh');
  await view(p, 'activity');
  ok(/Opened post-quantum account/.test(await p.textContent('#log')), 'Activity records it');
  await ctx.close();
}

// ---- A funded wallet: move in, send back from the post-quantum account -----
if (WORDS) {
  const { ctx, p } = await open('testnet');
  await p.waitForSelector('#words'); await p.fill('#words', WORDS);
  await p.click('#restore-form button[type=submit]');
  await p.waitForSelector('#zec-mini', { timeout: 60_000 });
  await p.waitForFunction(() => !document.querySelector('#coins .skeleton') && document.querySelectorAll('#coins .coin').length, null, { timeout: 120_000 }).catch(() => {});
  const main = (await p.textContent('#account code')).trim();
  const id = await openPq(p, 'funded wallet');
  await p.waitForFunction(() => !/Reading…/.test(document.querySelector('#pq-card')?.textContent || ''), null, { timeout: 60_000 }).catch(() => {});
  const before = await p.$$eval('#pq-card .pq-coins li b', (bs) => bs.map((b) => b.textContent));
  console.log(`#  held before: ${before.join(', ') || 'nothing'}`);

  await p.click('#pq-move');
  await p.waitForSelector('#send-dialog[open]');
  const option = (await p.$$eval('#pq-move-coin option', (os) => os.map((o) => [o.value, o.textContent]))).find(([, x]) => x.startsWith(`${COIN} `));
  if (!option) { ok(false, `the main account holds no ${COIN} to move`); }
  else {
    await p.selectOption('#pq-move-coin', option[0]);
    await p.fill('#pq-move-amount', '0.001');
    await p.click('#send-dialog .primary');
    ok(/Confirm: move 0\.001 /.test(await p.textContent('#send-dialog .primary')), `reviewed first: "${(await p.textContent('#send-dialog .primary')).trim()}"`);
    await p.click('#send-dialog .primary');
    ok(await waitNotice(p, /Moved 0\.001 .* to your post-quantum account/), `moved in: ${await noticeOf(p)}${(await p.textContent('#send-dialog .error').catch(() => '')) || ''}`);
    await p.waitForFunction((coin) => [...document.querySelectorAll('#pq-card .pq-coins li')].some((li) => li.textContent.includes(coin)), COIN, { timeout: 120_000 }).catch(() => {});
    const row = p.locator('#pq-card .pq-coins li', { hasText: COIN });
    ok(await row.count() === 1, `the post-quantum account holds ${COIN}: ${(await row.textContent().catch(() => '')).trim()}`);

    await row.locator('[data-pq-send]').click();
    await p.waitForSelector('#send-dialog[open]');
    ok(/Bonsai/.test(await p.textContent('#send-dialog .review')), 'the review says it is signed with Bonsai');
    await p.click('#pq-send-main');
    ok((await p.inputValue('#pq-send-to')) === main, '"To my main account" fills the main account ID');
    await p.fill('#pq-send-amount', '0.0005');
    await p.click('#send-dialog .primary');
    ok(/Confirm: send 0\.0005 /.test(await p.textContent('#send-dialog .primary')), 'reviewed first');
    const t0 = Date.now();
    await p.click('#send-dialog .primary');
    ok(await waitNotice(p, /Sent 0\.0005 .* from your post-quantum account/), `sent back, Bonsai-signed (${Date.now() - t0} ms): ${await noticeOf(p)}${(await p.textContent('#send-dialog .error').catch(() => '')) || ''}`);
    await p.waitForTimeout(4000);
    await view(p, 'apps');
    console.log(`#  held after: ${(await p.$$eval('#pq-card .pq-coins li b', (bs) => bs.map((b) => b.textContent))).join(', ')}`);
    await p.screenshot({ path: `${S}/pq-account-funded.png` });
  }
  ok(id !== main, 'the funded wallet\'s post-quantum account is its own');
  await ctx.close();
}

ok(errors.length === 0, `no page errors${errors.length ? `: ${errors.slice(0, 3).join(' | ')}` : ''}`);
await b.close();
