// WAL-6: the "official" badge comes from the set Nap ships, never the RPC.
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';
import { x25519 } from '@noble/curves/ed25519.js';
import { deriveIdentity } from '../src/core.js';
import { signReviewer } from '../src/connect-ops.js';
import { bridgedName, loadBridged, submitIntent, withReviewer } from '../src/ledger.js';
import { bridgedAsset } from '../src/market.js';
import { bridgesOf } from '../src/bridges.js';
import { b58decode } from '../src/solana.js';
import { hex, PROGRAM, sealNote, spendIntent } from '../src/object.js';
import { OFFICIAL, displayName, looksOfficial, officialSet } from '../src/official.js';

const here = dirname(fileURLToPath(import.meta.url));
const shipped = JSON.parse(readFileSync(join(here, '../public/config.json'), 'utf8'));

test('the pinned set is exactly ZEC and the bridges the shipped config declares, by derivation', () => {
  for (const net of shipped.networks) {
    const want = new Map([[net.zecAsset, 'ZEC.zy'], ...bridgesOf(net).map((b) => [b.asset, b.zy])]);
    // SPL tokens bridged from Solana (TESTZ), by mint.
    for (const t of net.bridges?.sol?.tokens || []) want.set(hex(bridgedAsset(net.bridges.sol.network, b58decode(t.mint))), `${t.symbol}.zy`);
    assert.deepEqual(new Map(Object.entries(OFFICIAL[net.chain])), want, net.id);
    for (const b of bridgesOf(net)) assert.equal(b.asset, hex(bridgedAsset(b.network, b.origin ? Uint8Array.from(Buffer.from(b.origin, 'hex')) : undefined)));
  }
  // Lending receipts come with their underlying; an unknown chain has ZEC only.
  assert.equal(officialSet(26460).size, 8);
  assert.deepEqual([...officialSet(99).values()], ['ZEC.zy', 'lZEC.zy']);
});

const identity = deriveIdentity('abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about');
const ZEC = shipped.zecAsset;
const ATTACKER = 'a7'.repeat(32);
const ETH = '9f5a2c088a0071ba7afcb2c74b9c7cc23f0f94c297d97aef68e50392c04acc6c';
const config = { id: 'mainnet', chain: 26460, rpcUrl: 'https://chain.test/rpc', zecAsset: ZEC };
// A node that lists its own token as ETH from Ethereum, and the real one.
const bridged = [
  { asset: ATTACKER, network: 'eip155:1', origin: '', decimals: 18 },
  { asset: ETH, network: 'eip155:1', origin: '', decimals: 18 },
];
globalThis.fetch = async (_url, init) => {
  const body = JSON.parse(init.body);
  const result = {
    zyn_status: { chain: 26460, epoch: 50 },
    zyn_market: { curves: [] },
    zyn_bridged: bridged,
    zyn_submitSigned: { receipts_json: { version: 1, items: [{ type: 'Spent', spent: [], created: [] }] } },
  }[body.method];
  return new Response(JSON.stringify({ jsonrpc: '2.0', id: body.id, result }), { status: 200 });
};
const toSelf = (asset) => {
  const note = { asset: Uint8Array.from(Buffer.from(asset, 'hex')), amount: 10n ** 18n, owner: identity.account, nonce: new Uint8Array(32).fill(3) };
  return spendIntent(identity.account, PROGRAM.privateTransfer, [], [{ note, enc: sealNote(x25519.getPublicKey(identity.viewing), new Uint8Array(32).fill(4), note) }]);
};
const cardFor = async (asset) => {
  let card;
  const review = await signReviewer({ config, identity }, async (c) => { card = c; return false; });
  await withReviewer(review, () => submitIntent(config, identity, toSelf(asset))).catch(() => {});
  return card.rows.find((r) => r.label === 'outputs').parts.find((p) => p.id === asset);
};

test('a token the node lists as ETH.zy is neither badged nor named so', async () => {
  assert.deepEqual(await cardFor(ATTACKER), { id: ATTACKER, you: false, official: false, name: null });
  assert.deepEqual(await cardFor(ETH), { id: ETH, you: false, official: true, name: 'ETH.zy' });
});

test('a bridged row whose address is not its derivation is dropped', async () => {
  assert.deepEqual((await loadBridged(config)).map((r) => r.asset), [ETH]);
});

test('a fake ETH.zy the RPC lists is never named with a .zy ticker', async () => {
  // A row that derives correctly, for a network Nap does not ship: the old
  // namer called anything on eip155:* "ETH.zy".
  const fake = hex(bridgedAsset('eip155:99999'));
  const row = { asset: fake, network: 'eip155:99999', origin: '', decimals: 18 };
  assert.equal(bridgedName(config, row), `${fake.slice(0, 8)}… (unverified bridged)`);
  assert.equal(bridgedName(config, { asset: ETH, network: 'eip155:1', origin: '', decimals: 18 }), 'ETH.zy');
  bridged.push(row);
  try {
    assert.ok((await loadBridged(config)).some((r) => r.asset === fake), 'the row itself holds');
    const part = await cardFor(fake);
    assert.equal(part.official, false);
    assert.ok(!/\.zy/i.test(String(part.name)), String(part.name));
  } finally { bridged.pop(); }
  // A launch ticker is anyone's: one dressed as an official coin is not shown.
  for (const t of ['ETH.zy', 'eth.ZY', 'ETH', 'ＥＴＨ.zy', 'BOLD', 'SOL. zy']) assert.ok(looksOfficial(t), t);
  for (const t of ['CAVE', 'ZYNNY', 'ETHER']) assert.ok(!looksOfficial(t), t);
  assert.equal(displayName(26460, ATTACKER, 'ETH.zy'), `${ATTACKER.slice(0, 8)}… (unverified)`);
  assert.equal(displayName(26460, ATTACKER, 'CAVE'), 'CAVE');
  assert.equal(displayName(26460, ETH, 'anything'), 'ETH.zy');
});

test('every official name and lending receipt name reads as look-alike, with or without .zy', () => {
  for (const chain of [26460, 212, 99]) {
    for (const name of officialSet(chain).values()) {
      const bare = name.replace(/\.zy$/, '');
      for (const t of [name, bare, bare.toUpperCase(), bare.toLowerCase(), ` ${bare} `, bare.normalize('NFKD'), [...bare].map((c) => String.fromCharCode(c.charCodeAt(0) + 0xfee0)).join('')]) {
        assert.ok(looksOfficial(t), `${chain}: ${JSON.stringify(t)}`);
      }
    }
  }
  for (const t of ['lZEC', 'LZEC', 'lzec.zy', 'lETH', 'lSOL', 'lBOLD', 'lBTC', 'lTESTZ', 'ｌＺＥＣ']) assert.ok(looksOfficial(t), t);
  for (const t of ['lCAVE', 'ZEC2', 'ETHER', 'CAVE']) assert.ok(!looksOfficial(t), t);
});

test('a name is compared only as plain ASCII: zero-width, Cyrillic and Greek look-alikes show no name', async () => {
  const { safeName } = await import('../src/typed-intent.js');
  const shared = JSON.parse(readFileSync(join(here, 'safe-name-vectors.json'), 'utf8'));
  const sdk = join(here, '../../../packages/zyn-sdk/test/fixtures/safe-name-vectors.json');
  const { existsSync } = await import('node:fs');
  if (existsSync(sdk)) assert.equal(readFileSync(sdk, 'utf8'), readFileSync(join(here, 'safe-name-vectors.json'), 'utf8'));
  for (const c of shared.cases) assert.equal(safeName(c.name), c.safe, JSON.stringify(c.name));
  for (const t of ['E‍TH', 'E‍TH.zy', 'ЕТН', 'ЕТН.zy', 'BΟLD', 'SοL', 'lZЕC']) {
    assert.ok(looksOfficial(t), JSON.stringify(t));
    assert.equal(displayName(26460, ATTACKER, t), `${ATTACKER.slice(0, 8)}… (unverified)`, JSON.stringify(t));
  }
  assert.ok(looksOfficial('e.t.h'), 'separators fold away');
  assert.equal(displayName(26460, ATTACKER, ' CAVE '), 'CAVE', 'a plain name is shown cleaned');
});
