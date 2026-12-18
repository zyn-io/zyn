// The post-quantum (Bonsai) Zyn account: Nap's frame must be the bytes the
// chain reads. `objectvm/tests/bonsai.rs` builds the pinned frame in Rust and
// replays it; this builds it from the same secret and intent.
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { initSync, zynBonsaiPublicKey, zynBonsaiSign, bonsaiKeyFromPhrase } from '../src/zec-pkg/nap_zec.js';
import { accountOf, bonsaiSignedFrame, SCHEME_BONSAI } from '../src/object.js';
import { deriveIdentity, exportKeys, importKeys } from '../src/core.js';

initSync({ module: readFileSync(new URL('../src/zec-pkg/nap_zec_bg.wasm', import.meta.url)) });
const v = JSON.parse(readFileSync(new URL('./bonsai-zyn-vectors.json', import.meta.url), 'utf8'));
const hex = (b) => Buffer.from(b).toString('hex');
const unhex = (s) => new Uint8Array(Buffer.from(s, 'hex'));
const WORDS = 'abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art';

test('a Bonsai-signed frame is the one the chain replays', async () => {
  const secret = unhex(v.secret);
  const pk = zynBonsaiPublicKey(secret);
  assert.equal(hex(pk), v.public_key);
  assert.equal(hex(accountOf(pk, SCHEME_BONSAI)), v.account);
  const frame = await bonsaiSignedFrame(pk, (payload) => zynBonsaiSign(secret, payload), v.chain, v.valid_until, unhex(v.intent));
  assert.equal(frame.length, v.frame_bytes);
  assert.equal(createHash('sha256').update(frame).digest('hex'), v.frame_sha256);
});

test('a wrong-sized key or signature is refused before framing', async () => {
  await assert.rejects(bonsaiSignedFrame(new Uint8Array(32), async () => new Uint8Array(7812), 7, 1, new Uint8Array(1)), /40 bytes/);
  await assert.rejects(bonsaiSignedFrame(new Uint8Array(40), async () => new Uint8Array(64), 7, 1, new Uint8Array(1)), /7,812 bytes/);
  assert.throws(() => zynBonsaiPublicKey(new Uint8Array(32)), /60 bytes/);
});

test('the Zyn Bonsai key comes from the phrase, apart from the Zcash one, and is sealed', () => {
  const a = deriveIdentity(WORDS);
  const b = deriveIdentity(WORDS);
  assert.equal(a.zynBonsai.length, 60);
  assert.deepEqual(a.zynBonsai, b.zynBonsai, 'the same words give the same key');
  assert.notDeepEqual(deriveIdentity(WORDS, '', 1).zynBonsai, a.zynBonsai, 'another account index, another key');
  for (const net of ['mainnet', 'testnet']) {
    assert.notEqual(hex(bonsaiKeyFromPhrase(WORDS, '', net, 0)), hex(a.zynBonsai), 'unlinkable to the ZIP 333 key');
  }
  const back = importKeys(JSON.parse(JSON.stringify(exportKeys(a, []))));
  assert.deepEqual(back.identity.zynBonsai, a.zynBonsai);
  // A record sealed before this opens without it.
  const old = exportKeys(a, []);
  delete old.zb;
  assert.equal(importKeys(old).identity.zynBonsai, undefined);
});
