// Jade end to end on testnet: the list reads a curve token from the
// public chain with no wallet; a buy goes through Nap in the browser.
//
//   JADE=http://localhost:4391 (wrangler pages dev public, in apps/jade)   NAP=http://localhost:4179 (nap-web preview)
//   TOKEN=<64-hex curve token on testnet>   PHRASE_FILE=<a funded testnet wallet's phrase>
//   node tests/jade.e2e.mjs
import { chromium } from 'playwright-core';
import { unlockNap, signAll } from './unlock.mjs';
import { readFileSync } from 'node:fs';
const JADE = process.env.JADE || 'http://localhost:4180';
const NAP = process.env.NAP || 'http://localhost:4179';
const WORDS = readFileSync(process.env.PHRASE_FILE, 'utf8').trim();
const TOKEN = process.env.TOKEN;
// The coin under test: its name and ticker as created (defaults: the first testnet coin).
const NAME = process.env.NAME || 'Zyn Test Stone';
const SYM = process.env.SYMBOL || 'ZTEST';
// The coin it is priced in (§166), and a buy in it above its curve's smallest.
const QUOTE = process.env.QUOTE || 'ZEC';
const AMOUNT = process.env.AMOUNT || '0.001';
// Pay for the buy with another bridged coin by a route (§167), e.g. VIA=BOLD.
const VIA = process.env.VIA || '';
const S = process.env.SHOTS || '/tmp';
const ok = (c, w) => { console.log(`${c ? 'PASS' : 'FAIL'}  ${w}`); if (!c) process.exitCode = 1; };
const b = await chromium.launch({ executablePath: process.env.CHROME || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome', headless: true });
const ctx = await b.newContext({ viewport: { width: 1280, height: 860 } });
const page = await ctx.newPage();
page.on('pageerror', (e) => console.log('jade error:', e.message));
await page.goto(`${JADE}/?network=testnet&nap=${NAP}`);
await page.waitForSelector(`[data-coin="${TOKEN}"]`, { timeout: 20000 });
// The board's row: name and ticker, and its market cap (in dollars when priced).
ok(await page.textContent(`[data-coin="${TOKEN}"]`).then((t) => t.includes(NAME) && t.includes(SYM)) && /^\$?\d[\d.,KM]*$/.test((await page.textContent(`[data-coin="${TOKEN}"] [data-k="mc"]`)).trim()), `the board lists ${SYM} with its market cap, from the public chain, without a wallet`);
await page.screenshot({ path: `${S}/jade-board.png` });
await page.click(`[data-coin="${TOKEN}"]`);
await page.waitForSelector(`#coin-title:has-text("${NAME}")`);
await page.waitForFunction((q) => document.querySelector('#coin-mcap').textContent.endsWith(` ${q}`), QUOTE);
const drawn = await page.waitForSelector('#chart canvas', { timeout: 20000 }).then(() => true, () => false);
ok(/%/.test(await page.textContent('#curve-pct')) && drawn, `coin page: cap ${await page.textContent('#coin-mcap')}, curve ${await page.textContent('#curve-pct')}, chart drawn`);
await page.fill('#trade-input', AMOUNT);
await page.waitForTimeout(200);
ok((await page.textContent('#trade-output')).includes(SYM) && (await page.textContent('#trade-min')).includes(SYM), `quote: ${await page.textContent('#trade-output')}, at least ${await page.textContent('#trade-min')}`);
// Connect through Nap in the browser.
await page.click('#wallet-button');
await page.waitForSelector('.jade-wallet-option');
const [popup] = await Promise.all([ctx.waitForEvent('page'), page.click('.jade-wallet-option:has-text("Nap in the browser")')]);
await unlockNap(popup, WORDS);
await popup.waitForSelector('#yes');
await popup.click('#yes');
await page.waitForFunction(() => !/Connect wallet/.test(document.querySelector('#wallet-button').textContent), null, { timeout: 60000 });
await page.waitForFunction(() => /You hold/.test(document.querySelector('#trade-balance').textContent), null, { timeout: 60000 });
ok(true, `connected: ${(await page.textContent('#wallet-button')).trim()} — ${await page.textContent('#trade-balance')}`);
// Buy: Nap shows what the chain says, with the floor; approve; the page collects after the seal.
async function trade(label, check) {
  await page.click('.trade-submit');
  await popup.waitForSelector('#yes', { timeout: 60000 });
  const approval = await popup.textContent('main');
  ok(check(approval) && /At least/.test(approval) && approval.includes(new URL(JADE).host), `${label}: Nap shows it as the chain prices it, with its floor, and names the site`);
  await popup.screenshot({ path: `${S}/jade-approve-${label}.png` });
  await popup.click('#yes');
  ok((await signAll(popup)).every((c) => /Sign: /.test(c)), 'Nap showed the signed fields before signing');
  await page.waitForFunction(() => /Placed|refused|Not enough|error|not answering/i.test(document.querySelector('#trade-status').textContent), null, { timeout: 90000 }).catch(() => {});
  ok(/Placed/.test(await page.textContent('#trade-status')), `${label}: ${await page.textContent('#trade-status')}`);
  await page.waitForFunction(() => /Filled|Settled/.test(document.querySelector('#trade-status').textContent), null, { timeout: 180000 }).catch(() => {});
  ok(/Filled/.test(await page.textContent('#trade-status')), `${label}, collected without a prompt: ${await page.textContent('#trade-status')}`);
}
if (VIA) {
  await page.click(`#trade-via [data-via]:has-text("${VIA}")`);
  await page.fill('#trade-input', AMOUNT);
  await page.waitForTimeout(300);
  const route = await page.textContent('#trade-route');
  ok(!(await page.isHidden('#trade-route-row')) && route.startsWith(`${VIA} → `) && route.includes(SYM), `route: ${route}, gets ${await page.textContent('#trade-output')}, at least ${await page.textContent('#trade-min')}`);
  await trade('buy', (t) => t.includes(`Swap ${VIA}.zy for ${SYM}`) && (t.includes(`Route${VIA}.zy →`) || t.includes(`Route ${VIA}.zy →`)) && /whole route comes back/.test(t));
} else {
  await trade('buy', (t) => t.includes(`Buy ${SYM} with ${AMOUNT} ${QUOTE}.zy`) && /If nobody else buys this epoch/.test(t));
}
await page.click('[data-trade="sell"]');
await page.fill('#trade-input', '12500');
await page.waitForTimeout(200);
await trade('sell', (t) => t.includes(`Sell 12,500 ${SYM}`));
await page.screenshot({ path: `${S}/jade-coin.png`, fullPage: true });
await page.goto(`${JADE}/portfolio?network=testnet&nap=${NAP}`).catch(() => {});
await b.close();
