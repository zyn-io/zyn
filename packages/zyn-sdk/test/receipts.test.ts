import test from 'node:test';
import assert from 'node:assert/strict';
import { parseReceipts, refusals, assertAccepted, ZynProtocolError, ZynRejected, WAD } from '../src/index.ts';

const h = (b: number) => `[${Array(32).fill(b).join(', ')}]`;

test('parses what the node prints for a swap, a pool and a claim', () => {
  const r = parseReceipts(`[Ordered { order: ${h(7)} }, Pooled { pool: ${h(1)}, shares: 12.5, source: ${h(2)} }, Claimed { created: [${h(3)}, ${h(4)}] }]`);
  assert.equal(r.length, 3);
  assert.equal(r[0].variant, 'Ordered');
  assert.equal(r[0].fields.order, '07'.repeat(32));
  assert.equal(r[1].fields.shares, 12n * WAD + WAD / 2n);
  assert.deepEqual(r[2].fields.created, ['03'.repeat(32), '04'.repeat(32)]);
});

test('numbers, flags, options, tuples and nested structs', () => {
  const [a] = parseReceipts('[OpenTermsSet { collection: [1, 2], listed_price: 0.05, cap: 20, unbacked_credit: false }]');
  assert.deepEqual(a.fields.collection, [1, 2], 'only exactly 32 bytes become a hash');
  assert.equal(a.fields.listed_price, 50_000_000_000_000_000n);
  assert.equal(a.fields.unbacked_credit, false);
  const [b] = parseReceipts('[X { a: Some(3), b: None, c: (1, 2), d: Inner { z: -4 }, e: 18446744073709551615 }]');
  assert.equal(b.fields.a, 3);
  assert.equal(b.fields.b, null);
  assert.deepEqual(b.fields.c, [1, 2]);
  assert.deepEqual(b.fields.d, { variant: 'Inner', fields: { z: -4 } });
  assert.equal(b.fields.e, 18446744073709551615n, 'a u64 past 2^53 stays exact');
});

test('a refusal is found, its reason unescaped, and assertAccepted throws it', () => {
  const rs = parseReceipts('[Refused("not enough: a \\"quote\\" and a \\\\ slash and \\u{e9}")]');
  assert.deepEqual(refusals(rs), ['not enough: a "quote" and a \\ slash and é']);
  assert.throws(() => assertAccepted(rs), (e) => e instanceof ZynRejected && /quote/.test(e.reason));
  assert.deepEqual(assertAccepted(parseReceipts('[Registered { account: [1] }]')).length, 1);
});

test('an empty list and unit variants parse', () => {
  assert.deepEqual(parseReceipts('[]'), []);
  assert.deepEqual(parseReceipts('[Sealed]'), [{ variant: 'Sealed', fields: {} }]);
});

test('malformed receipts are a ZynProtocolError, not a crash and not a guess', () => {
  const bad: unknown[] = [
    undefined, null, 5, {}, '', ' ', '[', ']', '[Ordered {', '[Ordered { order: }]', '[Ordered { order: [1, 2 }]',
    '[Ordered { order }]', '[Ordered { order: 1 order: 2 }]', '[Refused("unterminated)]', '[Refused("bad \\q escape")]',
    '[Refused("bad \\u{110000}")]', '[Refused("bad \\u{zz}")]', '[1, 2]', '["a"]', '[[1]]', 'Ordered { order: 1 }',
    '[Ordered { order: 1 }] trailing', '[Ordered { order: 1.0000000000000000001 }]', '[X { a: @ }]', '\u0000', '[X(1,]',
    '[X { a: 1,, }]', '[X { , }]',
  ];
  for (const b of bad) assert.throws(() => parseReceipts(b), ZynProtocolError, JSON.stringify(b));
});

test('hostile nesting and size are refused before they exhaust the stack or memory', () => {
  assert.throws(() => parseReceipts('[' + 'A('.repeat(5000) + ')'.repeat(5000) + ']'), /nested too deep/);
  assert.throws(() => parseReceipts('['.repeat(5000)), ZynProtocolError);
  assert.throws(() => parseReceipts('[' + 'A { x: 1 },'.repeat(500_000) + ']'), /larger than/);
});
