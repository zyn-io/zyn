// Programs quickstart: open programs on a devnet, deploy a vault program,
// wrap and unwrap ZEC.zy through it, read its view and its events, deploy a
// counter and call it. Local only.
//
//   bash packages/zyn-sdk/scripts/programs-quickstart.sh
//
// which builds and starts a devnet node on chain 7 and runs this against it.
// The programs are the committed builds of programs/examples (rebuild them
// with `bash programs/build.sh`). Keys are throwaway and made fresh each run.

import { spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import {
  ZynClient, RawKeySigner, Programs, ProgramReader, ProgramWriter, build, hex, h32, unhex, concat, u8, i128be, u64be,
  formatAmount, parseAmount, viewingKey, viewingSecret, nullifierKey, scan, fund, selfNote, deriveNonce, bridgedAsset,
  namedProgram, codeHash, deployOp, callOp, deployFee, callFee, programAddress, programAsset, callClaims, refundClaims, receiptsOf, topicOf,
  type Held, type Op,
} from '../src/index.ts';

const NODE = process.env.ZYN_DEVNET_NODE ?? 'http://127.0.0.1:8399';
const DEVNET = process.env.ZYN_DEVNET_BIN ?? 'zyn-devnet';
const DIR = process.env.ZYN_PROGRAMS_DIR ?? join(import.meta.dirname, '../../../objectvm/tests/programs');
const TOKEN = process.env.ZYN_SUBMIT_TOKEN;
const url = new URL(NODE);
if (!['127.0.0.1', 'localhost', '[::1]'].includes(url.hostname)) {
  console.error(`this example only talks to a node on this machine, not ${url.hostname}`);
  process.exit(1);
}
if (!TOKEN) {
  console.error('set ZYN_SUBMIT_TOKEN to the local devnet node\'s operator token (the script does this)');
  process.exit(1);
}

const ZEC = hex(bridgedAsset('programs-quickstart-zec'));
const client = new ZynClient({ url: NODE, chain: 7, trustFirstEpoch: true });
const programs = new Programs(client);

function holder(name: string) {
  const secret = globalThis.crypto.getRandomValues(new Uint8Array(32));
  const signer = new RawKeySigner(secret);
  const keys = { owner: signer.account, viewingSecret: viewingSecret(secret), nullifierKey: nullifierKey(secret) };
  return { name, secret, signer, keys, account: signer.account, accountHex: hex(signer.account), viewing: viewingKey(secret), nonces: 0 };
}
type Holder = ReturnType<typeof holder>;
const nonce = (h: Holder) => deriveNonce(h.secret, h.nonces++);
const balance = (notes: Held[], asset: string) => notes.filter((n) => n.asset === asset).reduce((s, n) => s + n.amount, 0n);

async function held(h: Holder, want?: (b: Held[]) => boolean): Promise<Held[]> {
  for (let i = 0; i < 40; i++) {
    const { held } = scan(await client.published(), h.keys);
    if (!want || want(held)) return held;
    await new Promise((r) => setTimeout(r, 500));
  }
  throw new Error(`${h.name}: the expected notes never appeared`);
}

async function send(h: Holder, op: Op, label: string) {
  const r = await client.submit(h.signer, op);
  console.log(`${label}: ${r.receipts.map((x) => x.variant).join(', ')}`);
  return r;
}

/// Redeem whatever a call left its caller: what its program paid, and the
/// unused part of its cycle budget.
async function redeem(h: Holder, callNonce: Uint8Array, label: string) {
  const owed = await client.claims([...callClaims(h.account, callNonce), ...refundClaims(h.account, callNonce)]);
  if (!owed.length) throw new Error(`${label}: nothing to claim`);
  await send(h, build.Claim({ owner: h.account, claims: owed.map((c) => c.id), outputs: owed.map((c) => selfNote(h.keys, h32(c.asset), c.amount)) }), label);
  return owed;
}

const alice = holder('alice');
const bob = holder('bob');
const status = await client.status();
console.log(`node: chain ${status.chain}, epoch ${status.epoch}`);

// 1. The operator opens programs: storage at 0.000001 ZEC.zy a byte, cycles
//    at 0.000000001 ZEC.zy each, calls up to 20M cycles. An operator op, so
//    it goes through zyn_submit.
const BYTE_PRICE = parseAmount('0.000001');
const CYCLE_PRICE = parseAmount('0.000000001');
const BUDGET = 2_000_000;
const terms = concat(u8(90), namedProgram('program-terms'), h32(ZEC), i128be(BYTE_PRICE), i128be(CYCLE_PRICE), u64be(20_000_000));
const opened = receiptsOf(await client.call('zyn_submit', { token: TOKEN, intent: hex(terms) }, { write: true }));
console.log(`operator opens programs: ${opened.map((r) => r.variant).join(', ')}`);
console.log('terms:', await programs.terms());

// 2. Fund two test accounts.
for (const h of [alice, bob]) await send(h, build.Register({ account: h.account, viewing: h.viewing }), `${h.name} registers`);
for (const h of [alice, bob]) {
  const r = spawnSync(DEVNET, ['credit', h.accountHex, '10', ZEC], { encoding: 'utf8', env: process.env });
  if (r.status !== 0) throw new Error(`zyn-devnet credit failed: ${r.stderr || r.stdout || r.error?.message}`);
}

// 3. Alice deploys the vault and pays for its code and 16 KiB of storage.
const vaultCode = readFileSync(join(DIR, 'vault.elf'));
const allowance = 16 * 1024;
const fee = deployFee(BYTE_PRICE, vaultCode.length, allowance) + callFee(CYCLE_PRICE, BUDGET);
const aliceNotes = await held(alice, (n) => balance(n, ZEC) > 0n);
const paid = fund(alice.keys, aliceNotes, ZEC, fee);
const salt = globalThis.crypto.getRandomValues(new Uint8Array(32));
const deployNonce = nonce(alice);
await send(alice, deployOp({ deployer: alice.account, code: new Uint8Array(vaultCode), salt, nonce: deployNonce, allowance, maxCycles: BUDGET, inputs: paid.inputs, change: paid.change }), `alice deploys the vault (pays up to ${formatAmount(fee)} ZEC.zy)`);
await redeem(alice, deployNonce, 'alice takes back the cycles her deploy did not use');
const vault = programAddress(alice.account, salt);
const record = await programs.get(vault);
if (!record || record.code !== hex(codeHash(vaultCode))) throw new Error('the vault is not at its address');
console.log(`vault at ${hex(vault).slice(0, 16)}…, code ${record.code.slice(0, 16)}…, upgradable: ${record.upgradable}`);

// 4. Bob wraps 2 ZEC.zy: he attaches it, the vault mints 2 of its own asset
//    and pays them to him as a claim he redeems into a note.
const share = hex(programAsset(vault, ZEC));
const bobNotes = await held(bob, (n) => balance(n, ZEC) > 0n);
const two = parseAmount('2');
const f = fund(bob.keys, bobNotes, ZEC, two + callFee(CYCLE_PRICE, BUDGET));
const wrapNonce = nonce(bob);
await send(bob, callOp({ caller: bob.account, target: vault, code: record.code, input: Uint8Array.of(0), nonce: wrapNonce, maxCycles: BUDGET, attach: [{ asset: ZEC, amount: two }], inputs: f.inputs, change: f.change }), 'bob wraps 2 ZEC.zy');
await redeem(bob, wrapNonce, 'bob claims his shares and his unused cycles');
const afterWrap = await held(bob, (n) => balance(n, share) > 0n);
console.log(`bob holds ${formatAmount(balance(afterWrap, ZEC))} ZEC.zy and ${formatAmount(balance(afterWrap, share))} vault shares`);

// 5. Anyone reads the vault's backing with a view (nothing is written).
const v = await programs.view(vault, new ProgramWriter().u8(2).hash(ZEC).finish());
const r = new ProgramReader(v.output);
console.log(`view (${v.cycles} cycles): the vault holds ${formatAmount(r.i128())} ZEC.zy against ${formatAmount(r.i128())} shares`);

// 6. Bob unwraps one share.
const one = parseAmount('1');
const taken = new Set<string>();
const g = fund(bob.keys, afterWrap, share, one, { taken });
const gf = fund(bob.keys, afterWrap, ZEC, callFee(CYCLE_PRICE, BUDGET), { taken });
const unwrapNonce = nonce(bob);
await send(bob, callOp({ caller: bob.account, target: vault, code: record.code, input: new ProgramWriter().u8(1).hash(ZEC).finish(), nonce: unwrapNonce, maxCycles: BUDGET, attach: [{ asset: share, amount: one }], inputs: [...g.inputs, ...gf.inputs], change: [...g.change, ...gf.change] }), 'bob unwraps 1 share');
await redeem(bob, unwrapNonce, 'bob claims his ZEC.zy and his unused cycles');
const end = await held(bob, (n) => balance(n, share) === parseAmount('1') && balance(n, ZEC) > parseAmount('8.99'));
console.log(`bob holds ${formatAmount(balance(end, ZEC))} ZEC.zy (9 less what his cycles cost) and ${formatAmount(balance(end, share))} shares`);

// 7. The vault's events, from the node's index.
const events = await programs.events(vault);
const names: Record<string, string> = { [hex(topicOf('wrapped'))]: 'wrapped', [hex(topicOf('unwrapped'))]: 'unwrapped' };
console.log(`events: ${events.map((e) => `${names[e.topic] ?? e.topic} at seq ${e.seq}`).join(', ')}`);

// 8. A counter, deployed with no fee paid by hand beyond its own bytes, and called.
const counterCode = readFileSync(join(DIR, 'counter.elf'));
const cfee = deployFee(BYTE_PRICE, counterCode.length, 1024) + callFee(CYCLE_PRICE, BUDGET);
const an = await held(alice, (n) => balance(n, ZEC) >= cfee);
const cp = fund(alice.keys, an, ZEC, cfee);
const csalt = globalThis.crypto.getRandomValues(new Uint8Array(32));
await send(alice, deployOp({ deployer: alice.account, code: new Uint8Array(counterCode), salt: csalt, nonce: nonce(alice), allowance: 1024, maxCycles: BUDGET, inputs: cp.inputs, change: cp.change }), 'alice deploys a counter');
const counter = programAddress(alice.account, csalt);
const counterCodeHash = hex(codeHash(counterCode));
for (let i = 0; i < 3; i++) {
  const notes = await held(bob, (n) => balance(n, ZEC) >= callFee(CYCLE_PRICE, BUDGET));
  const c = fund(bob.keys, notes, ZEC, callFee(CYCLE_PRICE, BUDGET));
  const n = nonce(bob);
  await send(bob, callOp({ caller: bob.account, target: counter, code: counterCodeHash, nonce: n, maxCycles: BUDGET, inputs: c.inputs, change: c.change }), `bob counts`);
  await redeem(bob, n, 'bob takes back his unused cycles');
}
const n = new ProgramReader((await programs.view(counter)).output).u64();
console.log(`the counter reads ${n}`);
if (n !== 3n) throw new Error('the counter should read 3');
console.log('done');
void unhex;
