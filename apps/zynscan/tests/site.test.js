import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';

const app = await readFile(new URL('../app.js', import.meta.url), 'utf8');
const html = await readFile(new URL('../index.html', import.meta.url), 'utf8');
const build = await readFile(new URL('../scripts/build.mjs', import.meta.url), 'utf8');

test('reads only the zynscan API, over the Zyn gateway, with no credentials', () => {
  assert.match(app, /mainnet: 'https:\/\/zyn-rpc\.cavebro\.win\/scan'/);
  assert.match(app, /testnet: 'https:\/\/zyn-rpc\.cavebro\.win\/scan-testnet'/);
  assert.equal((app.match(/fetch\(/g) || []).length, 1);
  assert.match(app, /credentials: 'omit'/);
  assert.match(app, /LOCAL && params\.get\('api'\)/, 'an API override is for localhost only');
  assert.match(build, /connect-src https:\/\/zyn-rpc\.cavebro\.win;/);
  assert.match(build, /script-src 'self';/);
});

test('says what it does not show, and never asks for an account', () => {
  assert.match(html, /never an account, an amount or an owner/);
  assert.doesNotMatch(app, /\/api\/account|trader|owner:/);
});

test('every value from the API is escaped or formatted before it reaches the page', () => {
  // The only unescaped interpolations allowed are the helpers that escape.
  assert.match(app, /const esc = /);
  assert.match(app, /const hash = \(h\) => `<span class="hash" title="\$\{esc\(h\)\}">/);
});

test('a clock row shows the time it posted, in UTC', () => {
  const src = app.match(/const utc = [^\n]*\n/)?.[0] + app.match(/function detail\(t\) \{[\s\S]*?\n\}\n/)?.[0];
  const ident = (x) => String(x);
  const detail = new Function('esc', 'hash', 'num', 'wad', `${src}; return detail;`)(ident, ident, ident, ident);
  assert.match(detail({ kind: 'Pay clock', detail: { at: 1793491200 } }), /2026-11-01 00:00:00 UTC/);
  assert.match(detail({ kind: 'Lending clock', detail: { at: 1793491200 } }), /2026-11-01 00:00:00 UTC/);
});

test('a lock page shows its public terms and links each paid release to Zcash', () => {
  const src = ['const isHex', 'const short', 'const hash', 'const num', 'const utc', 'const WAD', 'function wad']
    .map((s) => app.match(new RegExp(`${s.replace(/ /g, '\\s')}[\\s\\S]*?\\n(?=const |function |///|async )`))?.[0]).join('\n')
    + app.match(/function lockView\([\s\S]*?\n\}\n/)?.[0];
  const escSrc = app.match(/const esc = [^\n]*\n/)[0];
  const lockView = new Function('network', `${escSrc}${src}; return lockView;`)('mainnet');
  const hostile = lockView({ id: 'ab'.repeat(32), amount: '1', every: { days: 7 }, periods: null, released: '0', index: 0, state: '<img src=x>', stop: 'nobody', exits: [] });
  assert.doesNotMatch(hostile, /<img/);
  assert.match(hostile, /&lt;img src=x&gt;/);
  const txid = 'ee'.repeat(32);
  const html = lockView({
    id: 'ab'.repeat(32), asset: 'cd'.repeat(32), amount: '30000000000000000', every: { months: 1 },
    first_due: 1793491200, periods: 4, released: '60000000000000000', index: 2, state: 'active', stop: 'payer',
    exits: [{ index: 1, amount: '30000000000000000', kind: 'release', paid_by: txid }, { index: 3, amount: '60000000000000000', kind: 'refund', paid_by: null }],
  });
  for (const label of ['Lock', 'Amount per release', 'Releases', 'Released', 'Stop', 'State', 'Releases paid']) assert.match(html, new RegExp(`>${label}<`));
  // The same stop words as the Zyn Pay pages.
  assert.match(html, /<dt>Stop<\/dt><dd>Grantor can stop it<\/dd>/);
  assert.match(html, /every month/);
  assert.match(html, /2026-11-01 00:00:00 UTC/);
  assert.match(html, new RegExp(`href="https://mainnet\\.zcashexplorer\\.app/transactions/${txid}"`));
  assert.match(html, /refund/);
  assert.match(lockView({ id: 'ab'.repeat(32), amount: '1', every: { days: 7 }, periods: null, released: '0', index: 0, state: 'active', stop: 'nobody', exits: [] }), /<dd>No one can stop it<\/dd>/);
  assert.match(app, /\/api\/lock\/\$\{/);
  // As the Zyn Pay page shows it: full precision, "once" for a lock, plain states, releases made after a stop.
  const fine = lockView({ id: 'ab'.repeat(32), amount: '12345670000000000', every: { days: 1 }, first_due: 1793491200, periods: 1, released: '0', index: 0, state: 'unfunded', stop: 'nobody', exits: [] });
  assert.match(fine, /0\.01234567 ZEC once/);
  assert.doesNotMatch(fine, /every day/);
  assert.match(fine, /<dd>Waiting for payment<\/dd>/);
  assert.match(html, /<dd>Active<\/dd>/);
  assert.match(html, /0\.03 ZEC every month/);
  assert.match(html, /<dt>Releases<\/dt><dd class="mono">6<\/dd>/);
  const states = { ended: 'Ended', cancelled: 'Stopped' };
  for (const [state, label] of Object.entries(states)) assert.match(lockView({ id: 'ab'.repeat(32), amount: '1', every: { days: 1 }, periods: 2, released: '2', index: 2, state, stop: 'payer', exits: [] }), new RegExp(`<dd>${label}</dd>`));
  const stopped = lockView({ id: 'ab'.repeat(32), amount: '30000000000000000', every: { months: 1 }, periods: 2, released: '60000000000000000', index: 2, state: 'cancelled', stop: 'payer', exits: [] });
  assert.match(stopped, /<dt>Releases<\/dt><dd class="mono">2<\/dd>/);
  assert.match(stopped, /0\.06 ZEC · 2 paid out/);
  assert.match(lockView({ id: 'ab'.repeat(32), amount: '1', every: { days: 1 }, periods: 0, released: '123456789012345678', index: 1, state: 'ended', stop: 'nobody', exits: [] }), /0\.12345678 ZEC · 1 paid out/);
});
