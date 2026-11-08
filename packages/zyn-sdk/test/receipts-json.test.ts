import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { parseReceipts, parseReceiptsJson, receiptsOf, refusals, RECEIPT_V1, RECEIPT_VARIANTS, ZynProtocolError } from '../src/index.ts';
import { here } from './helpers.ts';

const F = JSON.parse(readFileSync(join(here, 'fixtures', 'receipts-v1.json'), 'utf8'));

test('RECEIPT_V1 names every variant Rust writes, with exactly its keys', () => {
  assert.equal(F.version, 1);
  const types = F.receipts.map((r: { type: string }) => r.type);
  assert.deepEqual([...types].sort(), Object.keys(RECEIPT_V1).sort());
  assert.deepEqual([...types].sort(), [...RECEIPT_VARIANTS].sort());
  for (const r of F.receipts) {
    const keys = Object.keys(r.json).filter((k) => k !== 'type').sort();
    assert.deepEqual(keys, Object.keys(RECEIPT_V1[r.type as keyof typeof RECEIPT_V1]).sort(), r.type);
  }
});

test('the JSON form and the deprecated Debug text read to the same receipt, for every variant', () => {
  for (const r of F.receipts) {
    const fromJson = parseReceiptsJson({ version: 1, items: [r.json] });
    const fromDebug = parseReceipts(r.debug);
    assert.deepEqual(fromJson, fromDebug, r.type);
  }
  const all = parseReceiptsJson({ version: 1, items: F.receipts.map((r: { json: unknown }) => r.json) });
  assert.deepEqual(refusals(all), ['a note may be spent once, and "this" one was']);
});

test('receiptsOf prefers receipts_json and falls back to the text', () => {
  const r = F.receipts.find((x: { type: string }) => x.type === 'Spent');
  const both = receiptsOf({ receipts: '[Refused("stale text")]', receipts_json: { version: 1, items: [r.json] } });
  assert.equal(both[0].variant, 'Spent');
  assert.equal(receiptsOf({ receipts: r.debug })[0].variant, 'Spent');
  assert.throws(() => receiptsOf({ receipts_json: { version: 1, items: [{ type: 'Spent' }] }, receipts: r.debug }), ZynProtocolError, 'a broken JSON form is not papered over with the text');
});

test('malformed receipts_json is a ZynProtocolError, never a guess', () => {
  const ok = F.receipts.find((x: { type: string }) => x.type === 'Pooled').json;
  const bad: unknown[] = [
    null, 'x', [], {}, { version: 2, items: [] }, { version: '1', items: [] }, { version: 1 }, { version: 1, items: {} },
    { version: 1, items: [null] }, { version: 1, items: [{}] }, { version: 1, items: [{ type: 'Mystery' }] },
    { version: 1, items: [{ type: 'toString' }] }, { version: 1, items: [{ type: '__proto__' }] },
    { version: 1, items: [{ ...ok, extra: 1 }] }, { version: 1, items: [{ ...ok, shares: 12 }] }, { version: 1, items: [{ ...ok, shares: '1.5' }] },
    { version: 1, items: [{ ...ok, pool: 'AB'.repeat(32) }] }, { version: 1, items: [{ ...ok, pool: 'ab' }] },
    { version: 1, items: [{ type: 'Minted', commitment: 'ab'.repeat(32), position: -1 }] },
    { version: 1, items: [{ type: 'Minted', commitment: 'ab'.repeat(32), position: 1.5 }] },
    { version: 1, items: [{ type: 'Sealed', checkpoint: {} }] }, { version: 1, items: [{ type: 'Refused', reason: 5 }] },
    { version: 1, items: [{ type: 'Spent', spent: ['ab'.repeat(32)], created: 'x' }] },
    { version: 1, items: Array(5000).fill({ type: 'Unlocked', notes: 1 }) },
  ];
  for (const b of bad) assert.throws(() => parseReceiptsJson(b), ZynProtocolError, JSON.stringify(b)?.slice(0, 80));
});
