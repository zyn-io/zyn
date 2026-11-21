// One deterministic sample of every user-facing op, with a distinct value in
// every field, so a transposed field changes the bytes and the checks Rust
// makes on `test/fixtures/ts-ops.json`.

import { OP_DEFS, OP_NAMES, encodeOp, hex, formatAmount, rustName, PROGRAM, RULE, callProgram, type Op, type OpName, type Output } from '../src/index.ts';

const fill = (b: number) => new Uint8Array(32).fill(b);
const W = 10n ** 18n;

const out = (seed: number): Output => ({
  note: { asset: fill(seed), amount: BigInt(seed) * W, owner: fill(seed + 1), nonce: fill(seed + 2) },
  enc: { epk: fill(seed + 3), ciphertext: new Uint8Array(144).fill(seed + 4) },
});

export interface Sample {
  op: OpName;
  value: Op;
  hex: string;
  /// The same op with a different named program: Rust must refuse it as the wrong program.
  wrongProgramHex: string;
  program: string;
  /// Rust field name -> first byte of that 32-byte field.
  hashes: Record<string, number>;
  /// Rust field name -> the text `Debug` prints for it.
  scalars: Record<string, string>;
  actor: string;
}

const debugFixed = (v: bigint) => { const s = formatAmount(v); return s.includes('.') ? s : `${s}.0`; };

export function samples(): Sample[] {
  return OP_NAMES.map((name) => {
    const def = OP_DEFS[name] as unknown as { actor: string; program: string; fields: Record<string, string> };
    const o: Record<string, unknown> = { op: name };
    const hashes: Record<string, number> = {};
    const scalars: Record<string, string> = {};
    let n = 0x20;
    const next = () => n++;
    const put = (field: string, kind: string) => {
      const k = next();
      switch (kind) {
        case 'acct': case 'hash': o[field] = fill(k); hashes[rustName(field)] = k; break;
        case 'fixed': { const v = BigInt(k) * W / 4n + 1n; o[field] = v; scalars[rustName(field)] = debugFixed(v); break; }
        case 'u8': o[field] = 1; scalars[rustName(field)] = '1'; break;
        case 'u32': o[field] = 1000 + k; scalars[rustName(field)] = String(1000 + k); break;
        case 'u64': o[field] = 900_000n + BigInt(k); scalars[rustName(field)] = String(900_000 + k); break;
        case 'bool': o[field] = true; scalars[rustName(field)] = 'true'; break;
        case 'inputs': o[field] = [{ commitment: fill(k), nullifier: fill(k + 1) }, { commitment: fill(k + 2), nullifier: fill(k + 3) }]; n += 4; break;
        case 'outputs': o[field] = [out(k)]; n += 6; break;
        case 'output': o[field] = out(k); n += 6; break;
        case 'hashes': o[field] = [fill(k), fill(k + 1)]; n += 2; break;
        case 'serials': o[field] = [3, 4]; break;
        case 'proof': o[field] = [{ sibling: fill(k), nodeIsRight: true }, { sibling: fill(k + 1), nodeIsRight: false }]; n += 2; break;
        case 'hops': o[field] = [{ kind: 'curveSell', token: fill(k) }, { kind: 'pool', pool: fill(k + 1), sellA: true }, { kind: 'curveBuy', token: fill(k + 2) }]; n += 3; break;
        case 'pay': o[field] = { asset: fill(k), amount: W, to: fill(k + 1) }; n += 2; break;
        case 'code': case 'data': o[field] = Uint8Array.of(k, k + 1); scalars[rustName(field)] = `[${k}, ${k + 1}]`; break;
        case 'optAcct': o[field] = fill(k); break;
        case 'attach': o[field] = [{ asset: fill(k), amount: W }, { asset: fill(k + 1), amount: 2n * W }]; n += 1; break;
        case 'every': o[field] = { months: 1 + (k % 11) }; scalars[rustName(field)] = `Months(${1 + (k % 11)})`; break;
        case 'optU32': o[field] = 2000 + k; scalars[rustName(field)] = `Some(${2000 + k})`; break;
        default: throw new Error(`no sample for ${kind}`);
      }
    };
    put(def.actor, 'acct');
    // A call names the code its target runs; any code will do for a sample.
    if (def.program === 'call') o.program = callProgram(fill(0x99));
    for (const [field, kind] of Object.entries(def.fields)) put(field, kind);
    const value = o as unknown as Op;
    const wrong = def.program === 'dao' ? 'claim' : 'dao';
    return {
      op: name, value, hex: hex(encodeOp(value)),
      wrongProgramHex: hex(encodeOp({ ...o, program: PROGRAM[wrong as keyof typeof PROGRAM] } as unknown as Op)),
      program: def.program === 'call' ? hex(o.program as Uint8Array) : RULE[def.program as keyof typeof RULE], hashes, scalars, actor: rustName(def.actor),
    };
  });
}
