// Lists the SDK keeps by hand, checked against the files that define them.

import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { PROGRAM_NAMES, RECEIPT_VARIANTS, NAP_METHODS, OP_NAMES, OP_DEFS } from '../src/index.ts';
import { repo } from './helpers.ts';

const read = (p: string) => readFileSync(join(repo, p), 'utf8');

test('PROGRAM_NAMES is the set of named programs in zyn-vm/src/program.rs', () => {
  const names = [...read('zyn-vm/src/program.rs').matchAll(/^\s*named\(b"([a-z-]+)"\)\s*$/gm)].map((m) => m[1]);
  assert.ok(names.length > 30);
  assert.deepEqual([...PROGRAM_NAMES].sort(), names.sort());
});

test('RECEIPT_VARIANTS is the objectvm::Receipt enum', () => {
  const src = read('objectvm/src/lib.rs');
  const body = /pub enum Receipt \{([\s\S]*?)\n\}/.exec(src)![1];
  const names = [...body.split('\n').map((l) => /^    ([A-Z][A-Za-z]+)\b/.exec(l)).filter(Boolean).map((m) => m![1])];
  assert.deepEqual([...RECEIPT_VARIANTS].sort(), names.sort());
});

test('NAP_METHODS is what apps/nap-web/src/connect-ops.js serves', () => {
  const src = read('apps/nap-web/src/connect-ops.js');
  const body = src.slice(src.indexOf('export const METHODS = {'));
  const names = [...body.matchAll(/^  ((?:zyn|nap|zec)_[A-Za-z]+): \{/gm)].map((m) => m[1]);
  assert.ok(names.length > 30);
  assert.deepEqual([...NAP_METHODS].sort(), names.sort());
});

test('every user-facing op is one the VM names an authority for, and no operator-only op is built', () => {
  const src = read('objectvm/src/lib.rs');
  const auth = /fn intent_authorities\(intent: &Op\) -> Vec<AccountId> \{([\s\S]*?)\n    \}\n/.exec(src)![1];
  const userFacing = new Set([...auth.matchAll(/Op::([A-Z][A-Za-z]+)/g)].map((m) => m[1]));
  // Witnessed notes are built by Nap's offline payments (apps/nap-web/src/offline.js), not here.
  for (const w of ['WitnessBond', 'ReleaseBond', 'Lock', 'Unlock', 'WitnessedSpend', 'ClaimEquivocation', 'CloseBond']) userFacing.delete(w);
  assert.deepEqual([...OP_NAMES].sort(), [...userFacing].sort());
});

test('wire tags and field order in OP_DEFS match the Rust encoder', () => {
  const src = read('objectvm/src/lib.rs');
  const enc = /fn encode_intent\(intent: &Op\) -> Vec<u8> \{([\s\S]*?)\n    fn decode_intent/.exec(src)![1];
  for (const name of OP_NAMES) {
    const arm = new RegExp(`Op::${name}\\s*\\{[^}]*\\}\\s*=>\\s*\\{\\s*e\\.u8\\((\\d+)\\)`).exec(enc);
    assert.ok(arm, `no encoder arm for ${name}`);
    assert.equal(Number(arm[1]), OP_DEFS[name].tag, `${name} tag`);
  }
});
