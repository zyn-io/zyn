// A connected site reads private-channel notes and lending positions only
// with the holder's leave, given once per site, network and wallet on a card
// naming what goes — and taken back with the connection (audit, 9 Oct 2026).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };

const { allowed, connectedTo, paySchedulesOf, SCOPES, scopesOf, withConnection, withPaySchedule, withScope, without } = await import('../src/connect-grants.js');
const { METHODS, siteNotes } = await import('../src/connect-ops.js');
const { PRIVACY } = await import('../src/pay.js');

const src = (f) => readFileSync(new URL(`../src/${f}`, import.meta.url), 'utf8');
const SITE = 'https://lend.zyn-network.com';
const ME = 'aa'.repeat(32);
const OTHER = 'bb'.repeat(32);

test('notes and positions wait for the holder\'s leave', () => {
  assert.equal(METHODS.zyn_poolNotes.scope, 'notes');
  assert.equal(METHODS.zyn_lendPositions.scope, 'positions');
  for (const [name, m] of Object.entries(METHODS)) {
    if (m.scope) assert.ok(SCOPES[m.scope], `${name} names a scope with a card`);
    if (m.scope) assert.equal(m.kind, 'read', `${name}: a scope gates a read`);
  }
  // Every card says what goes and what the site can learn from it.
  for (const s of Object.values(SCOPES)) assert.ok(s.what && s.shows && s.risk);
});

test('a read that mixes this wallet\'s key with a commitment the site names waits for the notes leave', () => {
  // zyn_receiptHash answers, for any deposit commitment, the hash only this
  // wallet can make: a site that compares it with published receipts learns
  // which deposits are this wallet's (NAP-5) — the link `notes` guards.
  assert.equal(METHODS.zyn_receiptHash.scope, 'notes');
  for (const [name, m] of Object.entries(METHODS)) {
    const body = String(m.run || '') + String(m.prepare || '');
    if (m.kind === 'read' && /p\??\.commitment/.test(body) && /secretKey/.test(body)) assert.ok(m.scope, `${name} needs a scope`);
  }
});

test('a connection allows no scope until the holder does, and only for that site, network and wallet', () => {
  let list = withConnection({}, SITE, 'testnet', ME, 1);
  assert.ok(connectedTo(list, SITE, 'testnet', ME));
  assert.equal(allowed(list, SITE, 'testnet', ME, 'notes'), false);
  list = withScope(list, SITE, 'testnet', ME, 'notes');
  assert.ok(allowed(list, SITE, 'testnet', ME, 'notes'));
  assert.equal(allowed(list, SITE, 'testnet', ME, 'positions'), false, 'one scope is not the other');
  assert.equal(allowed(list, 'https://evil.example', 'testnet', ME, 'notes'), false, 'another site');
  assert.equal(allowed(list, SITE, 'mainnet', ME, 'notes'), false, 'another network');
  assert.equal(allowed(list, SITE, 'testnet', OTHER, 'notes'), false, 'another wallet');
  assert.equal(allowed(list, SITE, 'testnet', null, 'notes'), false, 'no wallet open');
  assert.deepEqual(scopesOf(list, SITE, 'testnet', ME), ['notes']);
  // Allowing twice keeps one entry; an unknown scope is not kept.
  list = withScope(withScope(list, SITE, 'testnet', ME, 'notes'), SITE, 'testnet', ME, 'everything');
  assert.deepEqual(list[SITE].scopes, ['notes']);
});

test('disconnecting, or connecting again elsewhere, takes the leave back', () => {
  let list = withScope(withConnection({}, SITE, 'testnet', ME), SITE, 'testnet', ME, 'positions');
  assert.equal(allowed(without(list, SITE), SITE, 'testnet', ME, 'positions'), false);
  list = withConnection(list, SITE, 'mainnet', ME);
  assert.equal(allowed(list, SITE, 'mainnet', ME, 'positions'), false, 'a new connection starts with nothing');
  // A scope is not added to another network's or wallet's connection.
  assert.equal(withScope(list, SITE, 'testnet', ME, 'notes'), list);
  assert.equal(withScope(withConnection({}, SITE, 'testnet', OTHER), SITE, 'testnet', ME, 'notes')[SITE].scopes.length, 0);
});

test('a connection kept before accounts were (the phone app\'s) takes the account with the leave', () => {
  const list = withScope({ [SITE]: { network: 'testnet', at: 1 } }, SITE, 'testnet', ME, 'notes');
  assert.ok(allowed(list, SITE, 'testnet', ME, 'notes'));
  assert.equal(allowed({ [SITE]: { network: 'testnet', at: 1, scopes: ['notes'] } }, SITE, 'testnet', ME, 'notes'), false, 'no account, no leave');
});

test('a site gets no relayer signature and no spent note\'s commitment', () => {
  const c = (i) => String(i).repeat(64);
  const notes = [
    { i: 0, ch: 'sol', size: 100000000n, kind: 'in', commitment: c(1), state: 'in pool', at: 1, signature: 'sig0' },
    { i: 1, ch: 'eth', size: '10000000000000000', kind: 'in', commitment: c(2), state: 'to zyn', at: 2, signature: 'sig1' },
    { i: 2, ch: 'sol', size: '100000000', kind: 'out', commitment: c(3), state: 'sent', at: 3, signature: 'sig2' },
    { i: 3, ch: 'sol', size: '100000000', kind: 'note', commitment: c(4), state: 'spent', at: null },
    { i: 4, ch: 'mzbtc', size: '1000000000000000', kind: 'in', commitment: c(5), state: 'new', at: 5 },
    { i: 5, ch: 'sol', size: '1000000000', kind: 'out', commitment: c(6), state: 'burned', at: 6 },
  ];
  const out = siteNotes(notes);
  assert.ok(out.every((n) => !('signature' in n)), 'no relayer signature');
  assert.deepEqual(out.map((n) => n.commitment), [c(1), undefined, undefined, undefined, c(5), c(6)]);
  // What Zyn Lend's bridge and portfolio read stays: channel, size, kind, state.
  assert.deepEqual(out[0], { ch: 'sol', size: '100000000', kind: 'in', state: 'in pool', commitment: c(1) });
  assert.deepEqual(out.map((n) => n.state), notes.map((n) => n.state));
  assert.match(String(METHODS.zyn_poolNotes.run), /siteNotes\(/);
});

test('the connect window asks for a scope before the read runs, and its cards say so', () => {
  const app = src('connect-app.js');
  const handle = app.slice(app.indexOf('async function handle('), app.indexOf('// Unlocking.'));
  const gate = handle.indexOf('m.scope && !isAllowed(site, config.id, m.scope)');
  assert.ok(gate > 0, 'the scope is checked');
  assert.ok(gate < handle.indexOf("if (m.kind === 'read')"), 'before any read runs');
  assert.match(handle, /show\(scopeCard\(m\.scope\)\)[\s\S]*?decide\(\)[\s\S]*?allow\(site, config\.id, m\.scope\)/);
  assert.match(app, /Only if you allow it/);
  assert.match(app, /Disconnecting the site takes it back/);
  // Disconnecting drops the record, scopes and all.
  assert.match(app, /function forget\(origin\) \{ write\(CONNECTED_KEY, JSON\.stringify\(without\(/);
});

test('the phone app\'s browser asks for a scope too', () => {
  const b = src('nap-browser.js');
  const gate = b.indexOf('m.scope && !allowed(read(), origin, config.id, identity.accountHex, m.scope)');
  assert.ok(gate > 0 && gate < b.indexOf("if (m.kind === 'read' || m.kind === 'auto') return m.run"));
  assert.match(b, /function forget\(origin\) \{ keep\(without\(/);
});

test('payments: a scope of its own, and each site sees only the schedules it asked for', () => {
  assert.equal(METHODS.zyn_paySchedules.scope, 'payments');
  assert.ok(SCOPES.payments.what && SCOPES.payments.shows && SCOPES.payments.risk);
  // Its card carries the same privacy sentence as every pay card, inline.
  assert.ok(SCOPES.payments.risk.endsWith(` ${PRIVACY}`), SCOPES.payments.risk);
  const id = (n) => String(n).repeat(64);
  let list = withConnection(withConnection({}, SITE, 'testnet', ME), 'https://evil.example', 'testnet', ME);
  assert.equal(allowed(list, SITE, 'testnet', ME, 'payments'), false, 'not with the connection alone');
  list = withScope(list, SITE, 'testnet', ME, 'payments');
  assert.ok(allowed(list, SITE, 'testnet', ME, 'payments'));
  list = withPaySchedule(list, SITE, 'testnet', ME, id(1));
  list = withPaySchedule(list, SITE, 'testnet', ME, id(1));
  list = withPaySchedule(list, SITE, 'testnet', ME, id(2));
  assert.deepEqual(paySchedulesOf(list, SITE, 'testnet', ME), [id(1), id(2)], 'kept once each, in order');
  assert.deepEqual(paySchedulesOf(list, 'https://evil.example', 'testnet', ME), [], 'another site');
  assert.deepEqual(paySchedulesOf(list, SITE, 'mainnet', ME), [], 'another network');
  assert.deepEqual(paySchedulesOf(list, SITE, 'testnet', OTHER), [], 'another wallet');
  // Only ids are kept, and not for another network's or wallet's connection.
  assert.equal(withPaySchedule(list, SITE, 'testnet', ME, 'not an id'), list);
  assert.equal(withPaySchedule(list, SITE, 'mainnet', ME, id(3)), list);
  assert.equal(withPaySchedule(list, SITE, 'testnet', OTHER, id(3)), list);
  assert.equal(withPaySchedule(list, 'https://never.example', 'testnet', ME, id(3)), list);
  // Kept with the connection record: per network, through a switch and back
  // by the same wallet, but not for another wallet, and gone on disconnect.
  list = withPaySchedule(withConnection(list, SITE, 'mainnet', ME), SITE, 'mainnet', ME, id(4));
  assert.deepEqual(paySchedulesOf(list, SITE, 'mainnet', ME), [id(4)]);
  list = withConnection(list, SITE, 'testnet', ME);
  assert.deepEqual(paySchedulesOf(list, SITE, 'testnet', ME), [id(1), id(2)]);
  assert.equal(allowed(list, SITE, 'testnet', ME, 'payments'), false, 'the scope is asked again on a new connection');
  assert.deepEqual(paySchedulesOf(withConnection(list, SITE, 'testnet', OTHER), SITE, 'testnet', OTHER), []);
  assert.deepEqual(paySchedulesOf(withConnection(without(list, SITE), SITE, 'testnet', ME), SITE, 'testnet', ME), []);
  // A record of the phone app's (no account yet) takes the account with its first schedule.
  const phone = withPaySchedule({ [SITE]: { network: 'testnet', at: 1, scopes: [] } }, SITE, 'testnet', ME, id(5));
  assert.deepEqual(paySchedulesOf(phone, SITE, 'testnet', ME), [id(5)]);
});

test('every place a site is served keeps its schedules with its connection', () => {
  assert.match(src('connect-app.js'), /paySite:[\s\S]*?paySchedulesOf\(connections\(\), origin, net, account\)[\s\S]*?withPaySchedule\(connections\(\), origin, net, account, id\)/);
  assert.match(src('nap-browser.js'), /paySite:[\s\S]*?paySchedulesOf\(read\(\), origin, config\.id, identity\.accountHex\)[\s\S]*?withPaySchedule\(read\(\), origin, config\.id, identity\.accountHex, id\)/);
});

// NAP-9: the phone app kept a connection as origin → network only, so a site
// connected under one wallet was connected to the next wallet opened in the
// app. It now keeps and checks the account, as the connect window does.
test('the phone app\'s browser binds a connection to the wallet that made it', () => {
  const b = src('nap-browser.js');
  assert.match(b, /const isConnected = \(origin, net, account\) => connectedTo\(read\(\), origin, net, account\);/);
  assert.match(b, /function remember\(origin, net, account\) \{ keep\(withConnection\(read\(\), origin, net, account\)\); \}/);
  assert.equal((b.match(/isConnected\(origin, config\.id\)/g) || []).length, 0, 'every check names the wallet');
  assert.match(b, /isConnected\(origin, config\.id, identity\.accountHex\)/);
  assert.match(b, /remember\(origin, config\.id, identity\.accountHex\)/);
  // A record that names another wallet is not this one's connection.
  const list = withConnection({}, SITE, 'testnet', OTHER);
  assert.equal(connectedTo(list, SITE, 'testnet', ME), false);
  assert.equal(connectedTo({ [SITE]: { network: 'testnet', at: 1, scopes: [] } }, SITE, 'testnet', ME), false, 'nor one kept before the account was');
});
