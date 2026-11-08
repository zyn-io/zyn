// Quickstart: fund a test account, swap, read the receipt. Local only.
//
//   bash packages/zyn-sdk/scripts/quickstart.sh
//
// which builds and starts a devnet node on 127.0.0.1 and runs this against it.
// To run it by hand against a node you started yourself:
//
//   ZYN_DEVNET_NODE=http://127.0.0.1:8399 ZYN_SUBMIT_TOKEN=<the node's token> \
//   ZYN_DEVNET_BIN=<path to zyn-devnet> node packages/zyn-sdk/examples/quickstart.ts
//
// It refuses any node that is not on this machine. Keys are throwaway and
// made fresh each run.

import { spawnSync } from 'node:child_process';
import {
  ZynClient, RawKeySigner, build, hex, formatAmount, parseAmount, viewingKey, viewingSecret, nullifierKey, scan, fund,
  selfNote, deriveNonce, poolId, quoteAlone, withSlippage, claimId, orderId, bridgedAsset, h32, unhex,
  type Held, type PoolRow, type Op,
} from '../src/index.ts';

const NODE = process.env.ZYN_DEVNET_NODE ?? 'http://127.0.0.1:8399';
const DEVNET = process.env.ZYN_DEVNET_BIN ?? 'zyn-devnet';
const url = new URL(NODE);
if (!['127.0.0.1', 'localhost', '[::1]'].includes(url.hostname)) {
  console.error(`quickstart only talks to a node on this machine, not ${url.hostname}`);
  process.exit(1);
}
if (!process.env.ZYN_SUBMIT_TOKEN) {
  console.error('set ZYN_SUBMIT_TOKEN to the local devnet node\'s operator token (the quickstart script does this)');
  process.exit(1);
}

// Two test assets. ZEC.zy is the devnet's ZEC asset; the other is any 32 bytes.
const ZEC = '0e212262cb35bf6e88bc7d0a52b60a5cc70c2859b65966a2557229d2ea469201';
const TOKEN = hex(bridgedAsset('quickstart-token'));
const [assetA, assetB] = ZEC < TOKEN ? [ZEC, TOKEN] : [TOKEN, ZEC];

const client = new ZynClient({ url: NODE, chain: 212 });

/// A holder: one signing key, and the viewing and nullifier keys derived from it.
function holder(name: string) {
  const secret = globalThis.crypto.getRandomValues(new Uint8Array(32));
  const signer = new RawKeySigner(secret);
  const keys = { owner: signer.account, viewingSecret: viewingSecret(secret), nullifierKey: nullifierKey(secret) };
  return { name, secret, signer, keys, account: signer.account, accountHex: hex(signer.account), viewing: viewingKey(secret), nonces: 0 };
}
type Holder = ReturnType<typeof holder>;
const nonce = (h: Holder) => deriveNonce(h.secret, h.nonces++);

async function held(h: Holder, want?: (b: Held[]) => boolean): Promise<Held[]> {
  for (let i = 0; i < 40; i++) {
    const { held } = scan(await client.published(), h.keys);
    if (!want || want(held)) return held;
    await new Promise((r) => setTimeout(r, 500));
  }
  throw new Error(`${h.name}: the expected notes never appeared`);
}

const balance = (notes: Held[], asset: string) => notes.filter((n) => n.asset === asset).reduce((s, n) => s + n.amount, 0n);

function credit(h: Holder, amount: string, asset: string) {
  const r = spawnSync(DEVNET, ['credit', h.accountHex, amount, asset], { encoding: 'utf8', env: process.env });
  if (r.status !== 0) throw new Error(`zyn-devnet credit failed: ${r.stderr || r.stdout || r.error?.message}`);
}

async function send(h: Holder, op: Op, label: string) {
  const r = await client.submit(h.signer, op);
  console.log(`${label}: ${r.receipts.map((x) => x.variant).join(', ')}`);
  return r;
}

const alice = holder('alice');
const bob = holder('bob');
const status = await client.status();
console.log(`node: chain ${status.chain}, epoch ${status.epoch}`);

// 1. Register: publish where to pay each account.
for (const h of [alice, bob]) await send(h, build.Register({ account: h.account, viewing: h.viewing }), `${h.name} registers`);

// 2. Fund test accounts with the devnet faucet (a sealed deposit note, found like any deposit).
credit(alice, '100', assetA);
credit(alice, '400', assetB);
credit(bob, '10', ZEC);
const aliceNotes = await held(alice, (n) => balance(n, assetA) > 0n && balance(n, assetB) > 0n);
console.log(`alice holds ${formatAmount(balance(aliceNotes, assetA))} of A and ${formatAmount(balance(aliceNotes, assetB))} of B`);

// 3. Alice opens a pool.
const taken = new Set<string>();
const fa = fund(alice.keys, aliceNotes, assetA, parseAmount('100'), { taken });
const fb = fund(alice.keys, aliceNotes, assetB, parseAmount('400'), { taken });
await send(alice, build.CreatePool({
  provider: alice.account, assetA, assetB, amountA: parseAmount('100'), amountB: parseAmount('400'), feeBps: 30,
  nonce: nonce(alice), inputs: [...fa.inputs, ...fb.inputs], change: [...fa.change, ...fb.change],
}), 'alice creates a pool');

// 4. Bob swaps 1 ZEC.zy for the other asset. The pool comes from the public market read.
const market = await client.market<{ pools: PoolRow[] }>();
const id = hex(poolId(assetA, assetB));
const pool = market.pools.find((p) => p.id === id);
if (!pool) throw new Error('the pool is not in zyn_market yet');
const sellA = assetA === ZEC;
const amountIn = parseAmount('1');
const quote = quoteAlone(pool, sellA, amountIn);
const minOut = withSlippage(quote, 500);
console.log(`quote if alone in the batch: ${formatAmount(quote)}, signing for at least ${formatAmount(minOut)}`);

const bobNotes = await held(bob, (n) => balance(n, ZEC) > 0n);
const f = fund(bob.keys, bobNotes, ZEC, amountIn);
const swapNonce = nonce(bob);
const swap = await send(bob, build.Swap({
  trader: bob.account, pool: id, sellA, amountIn, minOut, nonce: swapNonce, inputs: f.inputs, change: f.change,
}), 'bob swaps');
const order = hex(orderId(bob.account, swapNonce));
console.log(`receipt: ${swap.receipts[0].variant} order ${(swap.receipts[0].fields.order as string) === order ? 'matches' : 'DIFFERS from'} the id derived locally`);

// 5. The proceeds appear as claims when the batch seals (the devnet seals every few seconds).
const claimIds = [0, 1, 2].map((k) => claimId(order, k));
const found = await client.waitForClaims(claimIds.slice(0, 1), { timeoutMs: 60_000, intervalMs: 500 });
const all = await client.claims(claimIds);
console.log(`bob is owed ${all.map((c) => `${formatAmount(c.amount)} of ${c.asset === assetA ? 'A' : 'B'}`).join(' and ') || 'nothing'}`);
if (!found.length) throw new Error('the batch did not seal in time');

// 6. Bob redeems the claims into notes of his own, and the balance shows it.
await send(bob, build.Claim({
  owner: bob.account, claims: all.map((c) => c.id), outputs: all.map((c) => selfNote(bob.keys, h32(c.asset), c.amount)),
}), 'bob claims');
const after = await held(bob, (n) => balance(n, sellA ? assetB : assetA) > 0n);
console.log(`bob now holds ${formatAmount(balance(after, ZEC))} ZEC.zy and ${formatAmount(balance(after, TOKEN))} of the test token`);
console.log('done');
void unhex;
