import test from 'node:test';
import assert from 'node:assert/strict';
import { onRequest } from '../functions/rpc/[[path]].js';

const env = { ZYN_RPC_URL: 'https://gateway.example/' };
const post = () => new Request('https://pay.zyn-network.com/rpc/x', { method: 'POST', body: '{"method":"zyn_status"}' });

test('the relay serves testnet only', async () => {
  const seen = [];
  const realFetch = globalThis.fetch;
  globalThis.fetch = async (url) => { seen.push(url); return new Response('{"jsonrpc":"2.0","id":1,"result":{}}'); };
  try {
    const ok = await onRequest({ request: post(), env, params: { path: ['testnet'] } });
    assert.equal(ok.status, 200);
    assert.deepEqual(seen, ['https://gateway.example/object']);
    // Mainnet (the empty route) and anything inherited from Object are not chains.
    for (const path of [[], '', ['mainnet'], ['constructor'], ['__proto__'], ['toString'], ['hasOwnProperty']]) {
      const r = await onRequest({ request: post(), env, params: { path } });
      assert.equal(r.status, 404, JSON.stringify(path));
    }
    assert.equal(seen.length, 1, 'nothing else reached the gateway');
  } finally {
    globalThis.fetch = realFetch;
  }
});
