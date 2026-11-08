// S13: an intent describes itself to a wallet.
//
// `objectvm` does not override `MicrochainVm::typed_intent`, so what the VM
// renders for a wallet today is the default: one `OpaqueIntent` struct with a
// single `intent` field, the SHA-256 of the canonical encoding. That is
// honest (it is what a holder approves) and it is not readable. `typedIntent`
// reproduces it exactly. `describeOp` is the SDK's own readable rendering for
// an app to show *next to* it; a wallet does not sign it.

import { sha256 } from '@noble/hashes/sha2.js';
import { hex, formatAmount, type Bytes32Like, h32 } from './bytes.ts';
import { encodeOp, OP_DEFS, type Op, type OpName } from './ops.ts';

export interface TypedIntent {
  primaryType: 'OpaqueIntent';
  fields: [{ name: 'intent'; type: 'bytes32'; value: string }];
}

/// `MicrochainVm::typed_intent` for objectvm, as it is today.
export function typedIntent(op: Op | Uint8Array): TypedIntent {
  const bytes = op instanceof Uint8Array ? op : encodeOp(op);
  return { primaryType: 'OpaqueIntent', fields: [{ name: 'intent', type: 'bytes32', value: hex(sha256(bytes)) }] };
}

export interface Described {
  title: string;
  /// Every field that changes the outcome, named. Amounts are decimal WAD.
  rows: [label: string, value: string][];
}

const short = (v: Bytes32Like) => {
  const s = hex(h32(v));
  return `${s.slice(0, 8)}…${s.slice(-4)}`;
};

function show(kind: string, v: unknown): string {
  switch (kind) {
    case 'acct': case 'hash': return short(v as Bytes32Like);
    case 'fixed': return formatAmount(v as bigint);
    case 'inputs': case 'outputs': return `${(v as unknown[]).length} note(s)`;
    case 'output': return '1 note';
    case 'hashes': case 'serials': case 'proof': case 'hops': return `${(v as unknown[]).length} item(s)`;
    case 'pay': return v ? `pays ${formatAmount((v as { amount: bigint }).amount)} of ${short((v as { asset: Bytes32Like }).asset)}` : 'no payment';
    default: return String(v);
  }
}

const words = (s: string) => s.replace(/([A-Z])/g, ' $1').toLowerCase().trim();

/// A readable summary of what the intent does, from the same fields that are
/// encoded. Inputs and change are summarised by count, because the notes are
/// the holder's own and are not what the trade is.
export function describeOp(op: Op): Described {
  const def = OP_DEFS[op.op as OpName] as unknown as { actor: string; program: string; fields: Record<string, string> };
  const o = op as unknown as Record<string, unknown>;
  const rows: [string, string][] = [['Acting as', show('acct', o[def.actor])], ['Rule', def.program]];
  for (const [name, kind] of Object.entries(def.fields)) rows.push([words(name), show(kind, o[name])]);
  return { title: words(op.op), rows };
}
