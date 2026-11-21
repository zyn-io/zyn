// RED-WEB-2 (red team, redteam-web 4e34696): a compromised node over-charges
// the ZEC withdrawal bridge fee beyond what the holder approved.
//
// The amount a withdrawal burns is amount + fee, and the fee was read from the
// node *after* the holder approved, with no cap. Now the fee is read once,
// shown, and passed to withdrawZec as approved; withdrawZec signs exactly that,
// refuses (FEE_CHANGED, nothing sent) when a fresh read differs, and never
// signs a fee above BRIDGE_FEE_CEILING_BPS (the published 0.5%).
//
// Brought over from the red team's PoC and un-skipped. Changed from theirs:
// withdrawZec now takes the approved fee, and the node stub answers status and
// submit so an honest withdrawal runs to the end — their `doesNotReject`
// could not hold for any fix, since their stub left zyn_status unanswered.
// The wallet still holds exactly `amount + the fee the holder was shown`.

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { registerHooks } from 'node:module';

// bridges.js -> origin.js reads import.meta.env (set by Vite); here, web build.
registerHooks({
  load(url, context, nextLoad) {
    const r = nextLoad(url, context);
    if (!url.endsWith('/src/origin.js')) return r;
    return { ...r, format: 'module', source: String(r.source).replace(/import\.meta\.env/g, '({})') };
  },
});
globalThis.location = { origin: 'https://nap.zyn-network.com', search: '' };

const store = new Map();
globalThis.localStorage = { getItem: (k) => (store.has(k) ? store.get(k) : null), setItem: (k, v) => store.set(k, String(v)), removeItem: (k) => store.delete(k) };

const { withdrawZec, zecWithdrawQuote, BRIDGE_FEE_CEILING_BPS } = await import('../src/bridges.js');
const { METHODS } = await import('../src/connect-ops.js');
const { zcashExitCommitment } = await import('../src/zcash-address.js');
const { deriveIdentity, hex, unhex } = await import('../src/core.js');
const { PROGRAM } = await import('../src/object.js');

const v = JSON.parse(readFileSync(new URL('./object-vectors.json', import.meta.url), 'utf8')).market;
const [U1] = v.exit_zcash_u1.split(' '); // a real mainnet unified address

const identity = deriveIdentity('abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art');
const ZEC = '0e212262cb35bf6e88bc7d0a52b60a5cc70c2859b65966a2557229d2ea469201';
const config = { chain: 26460, zcash: 'ZEC mainnet', zcashPrefix: 'u1', rpcUrl: 'https://chain.test/', zecAsset: ZEC };

const WAD = 10n ** 18n;
const amount = 1n * WAD;        // withdraw 1.0 ZEC.zy
const SHOWN_BPS = 10n;          // 0.1% — what the holder was shown / honest fee
const shownFee = (amount * SHOWN_BPS) / 10_000n;

// The wallet holds exactly amount + the fee the holder saw, in one note.
function fundExactly() {
  return [{ asset: ZEC, amount: amount + shownFee, commitment: 'cc'.repeat(32) }];
}

// `bridgeBps` is what the node answers for zyn_market *when it is asked*.
// zyn_exitCommitment echoes the browser's own commitment so the cross-check
// passes; submitted frames are kept to read what was signed.
let bridgeBps = SHOWN_BPS;
const asked = [];
const frames = [];
globalThis.fetch = async (url, init) => {
  const body = JSON.parse(init.body);
  asked.push(body.method);
  const reply = (result) => new Response(JSON.stringify({ jsonrpc: '2.0', id: body.id, result }), { status: 200 });
  switch (body.method) {
    case 'zyn_exitCommitment': {
      const salt = unhex(body.salt, 32);
      return reply({ destination: hex(zcashExitCommitment(body.address, salt, 'mainnet')) });
    }
    case 'zyn_market': return reply({ fees: { bridge_bps: Number(bridgeBps) } });
    case 'zyn_status': return reply({ chain: config.chain, epoch: 100 });
    case 'zyn_submitSigned': frames.push(body.frame); return reply({ receipts: '[Withdrawn]' });
    case 'zyn_exitReveal': return reply({ ok: true });
    default: return reply(null);
  }
};

/// How many outputs (change notes) the signed withdrawal makes: none means
/// it spends exactly amount + fee from the one note held.
function outputsOf(frameHex) {
  const at = frameHex.indexOf(hex(identity.account) + PROGRAM.withdraw);
  assert.ok(at > 0, 'the withdrawal intent is in the frame');
  const counts = at + (32 + 32 + 32 + 16 + 32) * 2; // holder, program, asset, amount, destination
  return parseInt(frameHex.slice(counts + 8, counts + 16), 16);
}

test('sanity: an honest node (fee == the shown fee) lets the funded withdrawal through', async () => {
  store.clear(); frames.length = 0;
  bridgeBps = SHOWN_BPS;
  await withdrawZec(config, identity, fundExactly(), U1, '1', SHOWN_BPS);
  assert.equal(frames.length, 1);
  assert.equal(outputsOf(frames[0]), 0, 'it burned exactly amount + the approved fee: no change');
});

test('SAFE: a ZEC withdrawal must spend only amount + the fee the holder approved', async () => {
  store.clear(); frames.length = 0; asked.length = 0;
  // The node now inflates the fee to 50% on the read made after the holder
  // approved the 0.1% figure.
  bridgeBps = 5_000n;
  await assert.rejects(withdrawZec(config, identity, fundExactly(), U1, '1', SHOWN_BPS), (e) => {
    assert.equal(e.code, 'FEE_CHANGED', e.message);
    assert.doesNotMatch(e.message, /Not enough to cover that/, 'it never tried to burn amount + 50%');
    return true;
  });
  assert.equal(frames.length, 0, 'nothing was signed or sent');
  assert.ok(!asked.includes('zyn_status'));
});

test('no fee above the published 0.5% is ever signed, even one the node states throughout', async () => {
  assert.equal(BRIDGE_FEE_CEILING_BPS, 50n);
  store.clear(); frames.length = 0; asked.length = 0;
  bridgeBps = 60n;
  await assert.rejects(zecWithdrawQuote(config, '1'), /above the 0\.5% Zyn publishes/);
  await assert.rejects(withdrawZec(config, identity, fundExactly(), U1, '1', 60n), /above the 0\.5%/);
  await assert.rejects(withdrawZec(config, identity, fundExactly(), U1, '1'), /No approved bridge fee/, 'a caller that approved no fee signs nothing');
  assert.deepEqual(asked, ['zyn_market'], 'only the quote asked anything');
  assert.equal(frames.length, 0);
  // At the ceiling it goes through.
  bridgeBps = 50n;
  const q = await zecWithdrawQuote(config, '1');
  assert.deepEqual([q.bps, q.fee, q.total, q.text], [50n, amount / 200n, amount + amount / 200n, '0.5%']);
});

test('the Nap Connect card shows the fee it will sign, and refuses one over the ceiling', async () => {
  const ctx = { config, identity };
  bridgeBps = 60n;
  await assert.rejects(METHODS.zyn_bridgeWithdraw.prepare(ctx, { key: 'zec', to: U1, amount: '1' }), /above the 0\.5%/);
  const src = readFileSync(new URL('../src/connect-ops.js', import.meta.url), 'utf8');
  const card = src.slice(src.indexOf('  zyn_bridgeWithdraw: {'), src.indexOf('// -------------------------------------------------------- private channel'));
  assert.match(card, /bridges\.withdrawZec\(ctx\.config, ctx\.identity, h\.held, to, wadText\(amount\), bps\)/, 'the card\'s fee is the one signed');
  assert.match(card, /bridges\.bridgeOut\(ctx\.config, ctx\.identity, h\.held, b, to, amount, bps\)/);
  assert.match(card, /feeRow\('ZEC\.zy'\)/);
});
