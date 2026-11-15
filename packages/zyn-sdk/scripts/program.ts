// Deploy and call programs from a terminal.
//
//   node packages/zyn-sdk/scripts/program.ts <command> [args]
//
//   register                                publish where to pay ZYN_KEY's account
//   terms                                   what deploying costs here
//   info <program>                          a program's record
//   code <code-id> <out-file>               save uploaded code, checked against its id
//   deploy <elf> [--allowance N] [--init HEX] [--immutable]
//   call <program> [--input HEX] [--attach ASSET:AMOUNT]... [--cycles N]
//   view <program> [--input HEX]
//   events <program> [--after SEQ]
//   claim <nonce>                           redeem what a call paid back, and its unused cycles
//
// Environment: ZYN_NODE (default http://127.0.0.1:8399), ZYN_CHAIN (default 7),
// ZYN_KEY (a 32-byte hex secret: the account that signs; only for deploy,
// call and claim). On a chain without a shipped checkpoint (a devnet) the
// first epoch the node reports is trusted, so use it against your own node.
// Amounts are decimals (`1.5`); a call's nonce is printed: it is the receipt
// for what the call pays back.

import { readFileSync, writeFileSync } from 'node:fs';
import {
  ZynClient, RawKeySigner, Programs, build, hex, h32, unhex, formatAmount, parseAmount, viewingKey, viewingSecret,
  nullifierKey, scan, fund, selfNote, deployOp, callOp, deployFee, callFee, programAddress, callClaims, refundClaims, codeHash,
  type Input, type Output,
} from '../src/index.ts';

const [cmd, ...rest] = process.argv.slice(2);
const flag = (name: string) => { const i = rest.indexOf(`--${name}`); return i >= 0 ? rest[i + 1] : undefined; };
const flags = (name: string) => rest.flatMap((v, i) => (rest[i - 1] === `--${name}` ? [v] : []));
const has = (name: string) => rest.includes(`--${name}`);
const die = (why: string): never => { console.error(why); process.exit(1); };
const hexArg = (v: string | undefined) => (v === undefined ? new Uint8Array() : /^([0-9a-f]{2})*$/.test(v) ? unhex(v) : die(`not lowercase hex: ${v}`));

const chain = Number(process.env.ZYN_CHAIN ?? 7);
const known = chain === 26460 || chain === 212;
const client = new ZynClient({ url: process.env.ZYN_NODE ?? 'http://127.0.0.1:8399', chain, trustFirstEpoch: !known });
const programs = new Programs(client);
const random32 = () => globalThis.crypto.getRandomValues(new Uint8Array(32));

function me() {
  const k = process.env.ZYN_KEY;
  if (!k || !/^[0-9a-f]{64}$/.test(k)) die('set ZYN_KEY to a 32-byte hex secret');
  const secret = unhex(k!);
  const signer = new RawKeySigner(secret);
  return { secret, signer, keys: { owner: signer.account, viewingSecret: viewingSecret(secret), nullifierKey: nullifierKey(secret) } };
}

/// Notes paying exactly `owed` (asset → amount), and the change.
async function pay(who: ReturnType<typeof me>, owed: [string, bigint][]) {
  const { held } = scan(await client.published(), who.keys);
  const taken = new Set<string>();
  const inputs: Input[] = [], change: Output[] = [];
  for (const [asset, amount] of owed) {
    if (amount <= 0n) continue;
    const f = fund(who.keys, held, asset, amount, { taken });
    inputs.push(...f.inputs);
    change.push(...f.change);
  }
  return { inputs, change };
}

const show = (v: unknown) => console.log(JSON.stringify(v, (_, x) => (typeof x === 'bigint' ? x.toString() : x instanceof Uint8Array ? hex(x) : x), 2));

switch (cmd) {
  case 'register': {
    const who = me();
    const r = await client.submit(who.signer, build.Register({ account: who.signer.account, viewing: viewingKey(who.secret) }));
    console.log(`${r.receipts.map((x) => x.variant).join(', ')}: account ${hex(who.signer.account)}`);
    break;
  }
  case 'terms': show(await programs.terms()); break;
  case 'info': show(await programs.get(rest[0] ?? die('info <program>'))); break;
  case 'code': {
    const bytes = await programs.code(rest[0] ?? die('code <code-id> <out-file>'));
    if (!bytes) die('no such code');
    writeFileSync(rest[1] ?? die('code <code-id> <out-file>'), bytes!);
    console.log(`${bytes!.length} bytes, id ${hex(codeHash(bytes!))}`);
    break;
  }
  case 'deploy': {
    const who = me();
    const code = new Uint8Array(readFileSync(rest[0] ?? die('deploy <elf>')));
    const allowance = Number(flag('allowance') ?? 16_384);
    const cycles = Number(flag('cycles') ?? 5_000_000);
    const terms = (await programs.terms()) ?? die('programs are not open on this chain');
    // Code already on the chain is named by its id alone, and not paid again.
    const uploaded = (await programs.code(codeHash(code))) !== null;
    const fee = deployFee(terms!.bytePrice, uploaded ? 0 : code.length, allowance, terms!.programOverhead) + callFee(terms!.cyclePrice, cycles);
    const { inputs, change } = await pay(who, [[terms!.feeAsset, fee]]);
    const salt = random32();
    const nonce = random32();
    const r = await client.submit(who.signer, deployOp({
      deployer: who.signer.account, code, uploaded, salt, nonce, allowance, init: hexArg(flag('init')), maxCycles: cycles,
      admin: has('immutable') ? null : who.signer.account, inputs, change,
    }));
    console.log(`receipts: ${r.receipts.map((x) => x.variant).join(', ')}`);
    console.log(`program ${hex(programAddress(who.signer.account, salt))}, code ${hex(codeHash(code))}, paid up to ${formatAmount(fee)}`);
    if (fee > 0n) console.log(`nonce ${hex(nonce)} (unused cycles back with: claim ${hex(nonce)})`);
    break;
  }
  case 'call': {
    const who = me();
    const target = rest[0] ?? die('call <program>');
    const rec = (await programs.get(target)) ?? die('no such program');
    const attach = flags('attach').map((a) => {
      const [asset, amount] = a.split(':');
      if (!/^[0-9a-f]{64}$/.test(asset ?? '') || !amount) die(`--attach ASSET:AMOUNT, not ${a}`);
      return { asset, amount: parseAmount(amount) };
    });
    const cycles = Number(flag('cycles') ?? 5_000_000);
    const terms = (await programs.terms()) ?? die('programs are not open on this chain');
    const owed = new Map<string, bigint>(attach.map((a) => [a.asset, a.amount]));
    const budget = callFee(terms!.cyclePrice, cycles);
    if (budget > 0n) owed.set(terms!.feeAsset, (owed.get(terms!.feeAsset) ?? 0n) + budget);
    const { inputs, change } = await pay(who, [...owed]);
    const nonce = random32();
    const r = await client.submit(who.signer, callOp({
      caller: who.signer.account, target, code: rec!.code, input: hexArg(flag('input')), nonce, attach,
      maxCycles: cycles, inputs, change,
    }));
    for (const x of r.receipts) show(x);
    console.log(`nonce ${hex(nonce)} (claim it with: claim ${hex(nonce)})`);
    break;
  }
  case 'view': {
    const v = await programs.view(rest[0] ?? die('view <program>'), hexArg(flag('input')));
    console.log(`output ${hex(v.output)} (${v.cycles} cycles)`);
    break;
  }
  case 'events': show(await programs.events(rest[0] ?? die('events <program>'), { afterSeq: Number(flag('after') ?? 0) })); break;
  case 'claim': {
    const who = me();
    const nonce = rest[0] ?? die('claim <nonce>');
    const owed = await client.claims([...callClaims(who.signer.account, nonce, 32), ...refundClaims(who.signer.account, nonce)]);
    if (!owed.length) die('nothing waits under that nonce');
    const r = await client.submit(who.signer, build.Claim({
      owner: who.signer.account, claims: owed.map((c) => c.id), outputs: owed.map((c) => selfNote(who.keys, h32(c.asset), c.amount)),
    }));
    console.log(`${r.receipts.map((x) => x.variant).join(', ')}: ${owed.map((c) => `${formatAmount(c.amount)} of ${c.asset}`).join(', ')}`);
    break;
  }
  default:
    die('commands: register, terms, info, code, deploy, call, view, events, claim (see the top of this file)');
}
