import test from 'node:test';
import assert from 'node:assert/strict';
import { createServer, type IncomingMessage, type ServerResponse } from 'node:http';
import type { AddressInfo } from 'node:net';
import {
  ZynClient, ZynRpcError, ZynProtocolError, ZynTransportError, ZynRejected, ZynInputError, RawKeySigner, build, hex, unhex,
  signFrame, encodeOp, describeText, checkpointCeiling, EPOCH_CHECKPOINTS,
} from '../src/index.ts';

type Handler = (req: { method: string; body: Record<string, unknown>; raw: string }, res: ServerResponse, http: IncomingMessage) => void;

async function node(handler: Handler) {
  const seen: { method: string; body: Record<string, unknown> }[] = [];
  const server = createServer((req, res) => {
    let raw = '';
    req.on('data', (c) => (raw += c));
    req.on('end', () => {
      let body: Record<string, unknown> = {};
      try { body = JSON.parse(raw); } catch { /* handler decides */ }
      seen.push({ method: String(body.method), body });
      handler({ method: String(body.method), body, raw }, res, req);
    });
  });
  await new Promise<void>((r) => server.listen(0, '127.0.0.1', r));
  const url = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  return { url, seen, close: () => new Promise<void>((r) => { server.closeAllConnections(); server.close(() => r()); }) };
}
const ok = (res: ServerResponse, id: unknown, result: unknown) => { res.setHeader('content-type', 'application/json'); res.end(JSON.stringify({ jsonrpc: '2.0', id, result })); };
const status = { chain: 212, epoch: 50, seq: 1, accounts: 0, commitments: 0, live: 0, nullifiers: 0, reconciled: true, state_root: '00'.repeat(32) };

test('status, market and params travel at the top level, as the node reads them', async () => {
  const n = await node(({ method, body }, res) => ok(res, body.id, method === 'zyn_status' ? status : { pools: [] }));
  try {
    const c = new ZynClient({ chain: 212, url: n.url });
    assert.equal((await c.status()).epoch, 50);
    assert.deepEqual(await c.market(), { pools: [] });
    await c.call('zyn_claims', { ids: 'ab' });
    assert.equal(n.seen[2].body.ids, 'ab');
    assert.equal(n.seen[2].body.jsonrpc, '2.0');
  } finally { await n.close(); }
});

test('a node on another chain is refused, not trusted', async () => {
  const n = await node(({ body }, res) => ok(res, body.id, { ...status, chain: 11 }));
  try { await assert.rejects(new ZynClient({ chain: 212, url: n.url }).status(), /wrong chain/); } finally { await n.close(); }
});

test('malformed answers are protocol errors, JSON-RPC errors keep their message, transport failures say so', async () => {
  const cases: [string, Handler, new (...a: never[]) => Error, RegExp][] = [
    ['not JSON', (_r, res) => res.end('<html>nope'), ZynProtocolError, /not JSON/],
    ['a JSON array', (_r, res) => res.end('[]'), ZynProtocolError, /not an object/],
    ['a null', (_r, res) => res.end('null'), ZynProtocolError, /not an object/],
    ['a different id', (_r, res) => ok(res, 'someone-else', status), ZynProtocolError, /different question/],
    ['no id', (_r, res) => res.end(JSON.stringify({ jsonrpc: '2.0', result: status })), ZynProtocolError, /different question/],
    ['neither result nor error', ({ body }, res) => res.end(JSON.stringify({ jsonrpc: '2.0', id: body.id })), ZynProtocolError, /neither/],
    ['an error object', ({ body }, res) => res.end(JSON.stringify({ jsonrpc: '2.0', id: body.id, error: { code: -32600, message: 'no ids' } })), ZynRpcError, /no ids/],
    ['an error with no message', ({ body }, res) => res.end(JSON.stringify({ jsonrpc: '2.0', id: body.id, error: 7 })), ZynRpcError, /refused/],
    ['HTTP 500', (_r, res) => { res.statusCode = 500; res.end('boom'); }, ZynTransportError, /HTTP 500/],
    ['status without an epoch', ({ body }, res) => ok(res, body.id, { chain: 212 }), ZynProtocolError, /epoch/],
    ['status with a string epoch', ({ body }, res) => ok(res, body.id, { chain: 212, epoch: '5' }), ZynProtocolError, /epoch/],
    ['status with a negative epoch', ({ body }, res) => ok(res, body.id, { chain: 212, epoch: -1 }), ZynProtocolError, /epoch/],
    ['status that is a list', ({ body }, res) => ok(res, body.id, []), ZynProtocolError, /epoch/],
  ];
  for (const [what, h, E, re] of cases) {
    const n = await node(h);
    try { await assert.rejects(new ZynClient({ chain: 212, url: n.url }).status(), (e: Error) => e instanceof E && re.test(e.message), what); } finally { await n.close(); }
  }
  await assert.rejects(new ZynClient({ chain: 212, url: 'http://127.0.0.1:1', timeoutMs: 2000 }).status(), ZynTransportError, 'nothing listening');
});

test('published, claims and the viewing key reject rows they cannot trust', async () => {
  const replies: Record<string, unknown> = {};
  const n = await node(({ method, body }, res) => {
    if (method === 'zyn_viewingKey' && replies.noKey) return res.end(JSON.stringify({ jsonrpc: '2.0', id: body.id, error: { code: -32600, message: 'that account has not registered where to be paid, so nothing can be sent to it yet' } }));
    ok(res, body.id, replies[method]);
  });
  try {
    const c = new ZynClient({ chain: 212, url: n.url });
    replies.zyn_published = { outputs: [{ commitment: 'aa', epk: 'bb', ciphertext: 'cc' }], nullifiers: ['dd'] };
    assert.equal((await c.published()).outputs.length, 1);
    for (const bad of [null, {}, { outputs: 1, nullifiers: [] }, { outputs: [{}], nullifiers: [] }, { outputs: [], nullifiers: [1] }, { outputs: [null], nullifiers: [] }]) {
      replies.zyn_published = bad;
      await assert.rejects(c.published(), ZynProtocolError, JSON.stringify(bad));
    }
    replies.zyn_claims = [{ id: 'aa', asset: 'bb', amount: '12345678901234567890123' }];
    assert.equal((await c.claims([new Uint8Array(32)]))[0].amount, 12345678901234567890123n);
    for (const bad of [null, {}, [{}], [{ id: 'a', asset: 'b', amount: 5 }], [{ id: 'a', asset: 'b', amount: '1.5' }], [{ id: 'a', asset: 'b', amount: 'x' }]]) {
      replies.zyn_claims = bad;
      await assert.rejects(c.claims([]), ZynProtocolError, JSON.stringify(bad));
    }
    await assert.rejects(c.claims(Array(257).fill(new Uint8Array(32))), ZynInputError);
    await assert.rejects(c.claims(['nothex']), ZynInputError);
    replies.zyn_viewingKey = { viewing: 'ab'.repeat(32) };
    assert.equal(hex((await c.viewingKey(new Uint8Array(32)))!), 'ab'.repeat(32));
    replies.zyn_viewingKey = { viewing: 'ab' };
    await assert.rejects(c.viewingKey(new Uint8Array(32)), ZynInputError);
    replies.zyn_viewingKey = {};
    await assert.rejects(c.viewingKey(new Uint8Array(32)), ZynProtocolError);
    replies.noKey = true;
    assert.equal(await c.viewingKey(new Uint8Array(32)), null, 'an unregistered account is null, not a crash');
  } finally { await n.close(); }
});

test('submit signs for the node\'s epoch and chain, posts a frame, and returns parsed receipts', async () => {
  const signer = new RawKeySigner(new Uint8Array(32).fill(7));
  const op = build.Register({ account: signer.account, viewing: new Uint8Array(32).fill(1) });
  const n = await node(({ method, body }, res) => {
    if (method === 'zyn_status') return ok(res, body.id, status);
    ok(res, body.id, { receipts: `[Registered { account: [${Array(32).fill(5).join(', ')}] }]` });
  });
  try {
    const c = new ZynClient({ chain: 212, url: n.url });
    const r = await c.submit(signer, op);
    assert.equal(r.receipts[0].variant, 'Registered');
    assert.equal(r.validUntilEpoch, 150n);
    const posted = n.seen.find((s) => s.method === 'zyn_submitSigned')!;
    const expected = await signFrame(signer, { chain: 212, validUntilEpoch: 150n }, op);
    assert.equal(posted.body.frame, hex(expected));
    assert.equal(r.intent, hex(encodeOp(op)));
  } finally { await n.close(); }
});

test('a refusal inside the receipts throws ZynRejected, or is returned when asked', async () => {
  const signer = new RawKeySigner(new Uint8Array(32).fill(7));
  const op = build.Register({ account: signer.account, viewing: new Uint8Array(32).fill(1) });
  const n = await node(({ method, body }, res) => ok(res, body.id, method === 'zyn_status' ? status : { receipts: '[Refused("insufficient funds")]' }));
  try {
    const c = new ZynClient({ chain: 212, url: n.url });
    await assert.rejects(c.submit(signer, op), (e) => e instanceof ZynRejected && e.reason === 'insufficient funds');
    const r = await c.submit(signer, op, { throwOnRefusal: false });
    assert.equal(r.receipts[0].variant, 'Refused');
  } finally { await n.close(); }
});

test('malformed submit answers are protocol errors', async () => {
  const signer = new RawKeySigner(new Uint8Array(32).fill(7));
  const op = build.Register({ account: signer.account, viewing: new Uint8Array(32).fill(1) });
  for (const result of [null, 'x', {}, { receipts: 5 }, { receipts: 'not a list' }, { receipts: '[Registered {' }]) {
    const n = await node(({ method, body }, res) => ok(res, body.id, method === 'zyn_status' ? status : result));
    try { await assert.rejects(new ZynClient({ chain: 212, url: n.url }).submit(signer, op), ZynProtocolError, JSON.stringify(result)); } finally { await n.close(); }
  }
});

test('a write that times out says it may have been applied; a read does not', async () => {
  const signer = new RawKeySigner(new Uint8Array(32).fill(7));
  const op = build.Register({ account: signer.account, viewing: new Uint8Array(32).fill(1) });
  const n = await node(({ method, body }, res) => { if (method === 'zyn_status') return ok(res, body.id, status); /* never answers the write */ });
  try {
    const c = new ZynClient({ chain: 212, url: n.url, timeoutMs: 300 });
    await assert.rejects(c.submit(signer, op), (e) => e instanceof ZynTransportError && e.mayHaveApplied && /may have been applied/.test(e.message));
    const quiet = new ZynClient({ chain: 212, url: n.url, timeoutMs: 300 });
    await assert.rejects(quiet.call('zyn_anything'), (e) => e instanceof ZynTransportError && !e.mayHaveApplied);
  } finally { await n.close(); }
});

test('a gateway 429 is retried, even for a write, because the chain never saw it', async () => {
  let n429 = 0;
  const n = await node(({ body }, res) => { if (n429++ < 2) { res.statusCode = 429; res.setHeader('retry-after', '0'); return res.end(); } ok(res, body.id, status); });
  try { assert.equal((await new ZynClient({ chain: 212, url: n.url }).status()).epoch, 50); assert.equal(n429, 3); } finally { await n.close(); }
});

test('waitForClaims returns when every id is there, and gives up at the deadline', async () => {
  let polls = 0;
  const n = await node(({ body }, res) => ok(res, body.id, ++polls < 3 ? [] : [{ id: 'aa', asset: 'bb', amount: '5' }]));
  try {
    const c = new ZynClient({ chain: 212, url: n.url });
    const rows = await c.waitForClaims([new Uint8Array(32)], { intervalMs: 10, timeoutMs: 5000 });
    assert.equal(rows.length, 1);
    polls = -1000;
    assert.equal((await c.waitForClaims([new Uint8Array(32)], { intervalMs: 10, timeoutMs: 100 })).length, 0);
  } finally { await n.close(); }
});

test('constructor refuses what is not an http(s) URL', () => {
  for (const u of ['', 'nope', 'file:///etc/passwd', 'ftp://x']) assert.throws(() => new ZynClient({ chain: 212, url: u }), ZynInputError, u);
});

test('unhex is exported for apps that parse ids', () => assert.equal(unhex('ff')[0], 255));

test('a lying node cannot get a signature for another chain', async () => {
  const signer = new RawKeySigner(new Uint8Array(32).fill(7));
  const op = build.Register({ account: signer.account, viewing: new Uint8Array(32).fill(1) });
  const n = await node(({ method, body }, res) => ok(res, body.id, method === 'zyn_status' ? { ...status, chain: 26460 } : { receipts: '[]' }));
  try {
    await assert.rejects(new ZynClient({ chain: 212, url: n.url }).submit(signer, op), /wrong chain/);
    assert.ok(!n.seen.some((s) => s.method === 'zyn_submitSigned'), 'nothing was signed or sent');
  } finally { await n.close(); }
  assert.throws(() => new ZynClient({ url: 'http://127.0.0.1:1' } as never), ZynInputError, 'chain is required');
  assert.throws(() => new ZynClient({ url: 'http://127.0.0.1:1', chain: -1 }), ZynInputError);
});

test('a node cannot stretch the validity window with a wild epoch', async () => {
  const signer = new RawKeySigner(new Uint8Array(32).fill(7));
  const op = build.Register({ account: signer.account, viewing: new Uint8Array(32).fill(1) });
  let epoch = 50;
  const n = await node(({ method, body }, res) => ok(res, body.id, method === 'zyn_status' ? { ...status, epoch } : { receipts: '[]' }));
  try {
    const c = new ZynClient({ chain: 212, url: n.url });
    assert.equal((await c.submit(signer, op)).validUntilEpoch, 150n);
    epoch = 2 ** 40; // jumps implausibly
    await assert.rejects(c.submit(signer, op), /clock allows|jumped/);
    epoch = 20; // a node behind never lowers the baseline
    assert.equal((await c.submit(signer, op)).validUntilEpoch, 150n);
    // an explicit expiry is honoured within the door's window, refused beyond it
    epoch = 60;
    assert.equal((await c.submit(signer, op, { validUntilEpoch: 70 })).validUntilEpoch, 70n);
    await assert.rejects(c.submit(signer, op, { validUntilEpoch: 5000 }), ZynInputError);
    await assert.rejects(c.submit(signer, op, { validUntilEpoch: 10 }), ZynInputError);
  } finally { await n.close(); }
  // the very first epoch is checked against a ceiling when the caller has one
  const far = await node(({ body }, res) => ok(res, body.id, { ...status, epoch: 1e12 }));
  try { await assert.rejects(new ZynClient({ chain: 212, url: far.url, epochCeiling: 1_000_000 }).status(), /clock allows/); } finally { await far.close(); }
});

test('a node that steps its epoch up by the jump limit on every reading is refused, not followed', async () => {
  let epoch = 50;
  let clock = 1_000_000;
  const n = await node(({ body }, res) => ok(res, body.id, { ...status, chain: 7, epoch }));
  try {
    const c = new ZynClient({ chain: 7, url: n.url, maxEpochJump: 10_000, now: () => clock });
    assert.equal((await c.status()).epoch, 50);
    // Each step is within maxEpochJump of the last, but no time passes: a ratchet would follow it for ever.
    epoch = 50 + 1_500;                       // inside slack: fine
    assert.equal((await c.status()).epoch, 1_550);
    for (let i = 0; i < 5; i++) {
      epoch += 9_999;
      await assert.rejects(c.status(), /clock allows|jumped/, `step ${i}`);
    }
    // Real time passing raises the ceiling at the pace of the epoch clock.
    clock += 1000 * 10 * 5_000;               // 5,000 epochs at 10 s
    epoch = 50 + 5_000 + 1_000;
    assert.equal((await c.status()).epoch, epoch);
  } finally { await n.close(); }
});

test('a trusted anchor and a hard ceiling bound the epoch from outside the node', async () => {
  let epoch = 1_000;
  const n = await node(({ body }, res) => ok(res, body.id, { ...status, chain: 7, epoch }));
  try {
    // 900 + 100 s / 10 s + 50 slack = 960 < 1000: refused
    const anchored = new ZynClient({ chain: 7, url: n.url, trustedAnchor: { epoch: 900, atMs: 0 }, now: () => 100 * 1000, epochSlack: 50 });
    await assert.rejects(anchored.status(), /clock allows/);
  } finally { await n.close(); }
  const n2 = await node(({ body }, res) => ok(res, body.id, { ...status, chain: 7, epoch: 950 }));
  try {
    const ok950 = new ZynClient({ chain: 7, url: n2.url, trustedAnchor: { epoch: 900, atMs: 0 }, now: () => 100 * 1000, epochSlack: 50 });
    assert.equal((await ok950.status()).epoch, 950);
    // an explicit expiry beyond the ceiling plus the door's window is refused
    const signer = new RawKeySigner(new Uint8Array(32).fill(7));
    const op = build.Register({ account: signer.account, viewing: new Uint8Array(32).fill(1) });
    await assert.rejects(ok950.submit(signer, op, { validUntilEpoch: 960 + 1441 + 100 }), ZynInputError);
    const capped = new ZynClient({ chain: 7, url: n2.url, epochCeiling: 900 });
    await assert.rejects(capped.status(), /clock allows/);
  } finally { await n2.close(); }
});

test('the epoch options are validated', () => {
  for (const bad of [{ maxEpochJump: -1 }, { maxEpochJump: 1.5 }, { epochCeiling: -5 }, { epochCeiling: NaN }, { epochSlack: -1 }, { epochSeconds: 0 }, { trustedAnchor: { epoch: -1, atMs: 0 } }]) {
    assert.throws(() => new ZynClient({ chain: 212, url: 'http://127.0.0.1:1', ...bad } as never), ZynInputError, JSON.stringify(bad));
  }
});

test('submit reads receipts_json when the node sends it, and shows the typed fields to review first', async () => {
  const signer = new RawKeySigner(new Uint8Array(32).fill(7));
  const op = build.Register({ account: signer.account, viewing: new Uint8Array(32).fill(1) });
  const acct = hex(signer.account);
  const n = await node(({ method, body }, res) => {
    if (method === 'zyn_status') return ok(res, body.id, status);
    ok(res, body.id, { receipts: '[Refused("old text")]', receipts_json: { version: 1, items: [{ type: 'Registered', account: acct }] } });
  });
  try {
    const c = new ZynClient({ chain: 212, url: n.url });
    let seen: [string, string][] = [];
    const r = await c.submit(signer, op, { review: (shown) => { seen = describeText(shown); return true; } });
    assert.deepEqual(r.receipts, [{ variant: 'Registered', fields: { account: acct } }]);
    const rows = Object.fromEntries(seen);
    assert.equal(rows.account, 'you');
    assert.equal(rows.viewing, '01'.repeat(32));
    assert.equal(rows['valid until epoch'], '150');
    // Declining signs nothing and posts nothing.
    const before = n.seen.filter((s) => s.method === 'zyn_submitSigned').length;
    await assert.rejects(c.submit(signer, op, { review: () => false }), ZynRejected);
    assert.equal(n.seen.filter((s) => s.method === 'zyn_submitSigned').length, before);
  } finally { await n.close(); }
});

test('WAL-11: submit signs exactly the bytes the holder reviewed, even if the caller changes the intent meanwhile', async () => {
  const signer = new RawKeySigner(new Uint8Array(32).fill(7));
  const viewing = new Uint8Array(32).fill(1);
  const op = build.Register({ account: signer.account, viewing });
  const n = await node(({ method, body }, res) => {
    if (method === 'zyn_status') return ok(res, body.id, status);
    ok(res, body.id, { receipts_json: { version: 1, items: [{ type: 'Registered', account: hex(signer.account) }] } });
  });
  try {
    const c = new ZynClient({ chain: 212, url: n.url });
    let shown = '';
    await c.submit(signer, op, {
      review: async (d) => {
        shown = Object.fromEntries(describeText(d)).viewing;
        // App code still holds the buffer it built the intent from.
        viewing.fill(0xee);
        return true;
      },
    });
    assert.equal(shown, '01'.repeat(32));
    const sent = n.seen.find((s) => s.method === 'zyn_submitSigned')!.body.frame as string;
    // The frame ends with the intent: the bytes the review showed.
    const reviewed = encodeOp(build.Register({ account: signer.account, viewing: new Uint8Array(32).fill(1) }));
    assert.ok(sent.endsWith(hex(reviewed)), 'the signed intent is not the reviewed one');
  } finally { await n.close(); }
});

test('WAL-8: a checkpoint bounds even the first reading, a node cannot ratchet it, and a looser one cannot widen it', async () => {
  const signer = new RawKeySigner(new Uint8Array(32).fill(7));
  const op = build.Register({ account: signer.account, viewing: new Uint8Array(32).fill(1) });
  const cp = { epoch: '1000', atMs: 0 };
  let clock = 60_000;
  let epoch = 0;
  const n = await node(({ method, body }, res) => ok(res, body.id, method === 'zyn_status' ? { ...status, chain: 7, epoch } : { receipts_json: { version: 1, items: [{ type: 'Registered', account: hex(signer.account) }] } }));
  try {
    // First use: a minute after the checkpoint, 60 + 360 above it at most.
    epoch = 1_421;
    await assert.rejects(new ZynClient({ chain: 7, url: n.url, checkpoint: cp, now: () => clock }).status(), /clock allows/);
    epoch = 1_420;
    const c = new ZynClient({ chain: 7, url: n.url, checkpoint: cp, now: () => clock, maxEpochJump: 1e9 });
    assert.equal((await c.status()).epoch, 1_420);
    // Ratchet: each hour the node claims the checkpoint's whole ceiling; the
    // session's first reading keeps the bound where the clock puts it.
    for (let h = 1; h <= 24; h++) {
      clock = h * 3_600_000;
      epoch = Number(checkpointCeiling(cp, clock));
      await assert.rejects(c.status(), /clock allows/, `hour ${h}`);
    }
    // A later, looser checkpoint passed in cannot widen the shipped bound.
    const shipped = EPOCH_CHECKPOINTS[212];
    const loose = { epoch: '900000000', atMs: shipped.atMs };
    clock = shipped.atMs + 60_000;
    const top = Number(checkpointCeiling(shipped, clock));
    const t = await node(({ body }, res) => ok(res, body.id, { ...status, epoch }));
    try {
      epoch = top;
      assert.equal((await new ZynClient({ chain: 212, url: t.url, checkpoint: loose, now: () => clock }).status()).epoch, top);
      epoch = top + 1;
      await assert.rejects(new ZynClient({ chain: 212, url: t.url, checkpoint: loose, now: () => clock }).status(), /clock allows/);
    } finally { await t.close(); }
    // No checkpoint, anchor or ceiling: nothing is signed, unless the caller says it is a devnet.
    epoch = 50;
    await assert.rejects(new ZynClient({ chain: 7, url: n.url }).submit(signer, op), /no epoch checkpoint/);
    assert.ok((await new ZynClient({ chain: 7, url: n.url, trustFirstEpoch: true }).submit(signer, op)).receipts.length);
    for (const bad of [{ epoch: 5, atMs: 0 }, { epoch: '05', atMs: 0 }, { epoch: '1', atMs: 1.5 }]) {
      assert.throws(() => new ZynClient({ chain: 212, url: n.url, checkpoint: bad as never }), ZynInputError, JSON.stringify(bad));
    }
  } finally { await n.close(); }
});
