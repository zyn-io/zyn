// The relays tell the gateway who is asking, so its rate limit is per visitor
// rather than one budget for every Nap user behind Cloudflare's addresses —
// and only with the key, so nobody else can choose whose budget they spend.
import { test } from 'node:test';
import assert from 'node:assert/strict';

const rpc = await import(new URL('../functions/rpc/[[path]].js', import.meta.url));
const zec = await import(new URL('../functions/zec/[[path]].js', import.meta.url));

async function sent(mod, env, path, body, visitor = '203.0.113.7') {
  let seen;
  const real = globalThis.fetch;
  globalThis.fetch = async (url, init) => { seen = { url, headers: init.headers }; return new Response('{}'); };
  try {
    const request = new Request('https://nap.example/x', {
      method: 'POST', body, headers: visitor ? { 'cf-connecting-ip': visitor } : {},
    });
    await mod.onRequest({ request, env: { ZYN_RPC_URL: 'https://gw.example', ...env }, params: { path } });
  } finally { globalThis.fetch = real; }
  return seen;
}

for (const [name, mod, path, body] of [['rpc', rpc, ['testnet'], '{}'], ['zec', zec, ['testnet'], new Uint8Array([1])]]) {
  test(`${name}: the visitor's address goes to the gateway with the relay key`, async () => {
    const s = await sent(mod, { ZYN_RELAY_KEY: 'k' }, path, body);
    assert.ok(s, 'the request was relayed');
    assert.equal(s.headers['x-zyn-client'], '203.0.113.7');
    assert.equal(s.headers['x-zyn-relay-key'], 'k');
  });

  test(`${name}: without a key, or without a visitor address, neither header is sent`, async () => {
    const none = await sent(mod, {}, path, body);
    assert.equal(none.headers['x-zyn-client'], undefined);
    assert.equal(none.headers['x-zyn-relay-key'], undefined);
    const anon = await sent(mod, { ZYN_RELAY_KEY: 'k' }, path, body, null);
    assert.equal(anon.headers['x-zyn-relay-key'], undefined, 'the key never travels alone');
  });
}

// The operator's methods take the operator's token, and the wallet never calls
// one, so the relay does not carry them (LF-10). The method is read the way
// the node reads it — the first "method" key, raw — so a body that parses one
// way in JavaScript and another in the node cannot carry one past.
async function relayed(body) {
  let called = false;
  const real = globalThis.fetch;
  globalThis.fetch = async () => { called = true; return new Response('{}'); };
  let response;
  try {
    const request = new Request('https://nap.example/x', { method: 'POST', body });
    response = await rpc.onRequest({ request, env: { ZYN_RPC_URL: 'https://gw.example' }, params: { path: ['testnet'] } });
  } finally { globalThis.fetch = real; }
  return { called, status: response.status };
}

test('rpc: operator methods are not relayed', async () => {
  for (const m of ['zyn_submit', 'zyn_mintItem', 'zyn_depositWatched', 'zyn_bridgeExits']) {
    const r = await relayed(JSON.stringify({ jsonrpc: '2.0', id: 1, method: m, token: 'guess' }));
    assert.equal(r.called, false, `${m} must not reach the gateway`);
    assert.equal(r.status, 403);
  }
});

test('rpc: a second "method" key cannot hide the one the node reads', async () => {
  const r = await relayed('{"method":"zyn_submit","method":"zyn_status"}');
  assert.equal(r.called, false);
  assert.equal(JSON.parse('{"method":"zyn_submit","method":"zyn_status"}').method, 'zyn_status', 'JSON.parse alone would have passed it');
});

test('rpc: whitespace the node trims and JavaScript does not cannot hide one', async () => {
  // U+0085 is whitespace to Rust's trim_start and not to String.trimStart.
  const r = await relayed('{"method":\u0085"zyn_submit","token":"guess"}');
  assert.equal(r.called, false);
});

test('rpc: the wallet\'s own methods still go through', async () => {
  for (const m of ['zyn_status', 'zyn_submitSigned', 'zyn_claims', 'zyn_depositAddress']) {
    const r = await relayed(JSON.stringify({ jsonrpc: '2.0', id: 1, method: m }));
    assert.equal(r.called, true, m);
  }
});

// One IPv6 subscriber holds a whole /64, so keying the limit by the full
// address gave each of them 2^64 budgets (LF-15). However the address is
// written, the relay sends its /64.
for (const [name, mod] of [['rpc', rpc], ['zec', zec]]) {
  test(`${name}: an IPv6 visitor is keyed by their /64`, async () => {
    const key = async (ip) => (await sent(mod, { ZYN_RELAY_KEY: 'k' }, ['testnet'], name === 'rpc' ? '{}' : new Uint8Array([1]), ip)).headers['x-zyn-client'];
    const same = ['2001:db8:1:2:aaaa:bbbb:cccc:1', '2001:db8:1:2::5', '2001:DB8:1:2:5::', '2001:0db8:0001:0002:0:0:0:9'];
    for (const ip of same) assert.equal(await key(ip), '2001:db8:1:2::/64', ip);
    assert.equal(await key('2001:db8::1:2:3:4'), '2001:db8:0:0::/64');
    assert.equal(await key('2001:db8::2:3:4'), '2001:db8:0:0::/64', 'wherever the zeros fall');
    assert.notEqual(await key('2001:db8:1:3::5'), '2001:db8:1:2::/64');
    assert.equal(await key('203.0.113.7'), '203.0.113.7', 'IPv4 as it was');
    assert.equal(await key('::ffff:203.0.113.7'), '203.0.113.7', 'an IPv4-mapped address is its IPv4');
    assert.equal(await key('1:2:3:4:5:6:7:8::9'), '1:2:3:4:5:6:7:8::9', 'too many groups: as it came, not a thrown error');
  });
}

// NAP-8: a relay's routes are a plain object, so a path that names one of its
// inherited properties (constructor, toString, __proto__) was a route too,
// forwarding the body to a junk upstream path. Only a route the relay lists
// is one.
const eth = await import(new URL('../functions/eth/[[path]].js', import.meta.url));
const attend = await import(new URL('../functions/attend/[[path]].js', import.meta.url));
test('a path naming an inherited property is no route on any relay', async () => {
  const env = { ZYN_RPC_URL: 'https://gw.example', ZYN_ATTEND_URL: 'https://attend.example', ZYN_ATTEND_TESTNET_URL: 'https://attend.example' };
  for (const name of ['constructor', '__proto__', 'toString', 'hasOwnProperty', 'valueOf']) {
    for (const [label, mod, path, method] of [['rpc', rpc, [name], 'POST'], ['zec', zec, [name], 'POST'], ['eth', eth, [name], 'POST'], ['attend', attend, [name], 'GET'], ['attend', attend, [name, 'events'], 'GET'], ['attend', attend, ['testnet', name], 'POST']]) {
      let called = false;
      const real = globalThis.fetch;
      globalThis.fetch = async () => { called = true; return new Response('{}'); };
      let response;
      try {
        const request = new Request('https://nap.example/x', method === 'POST' ? { method, body: '{"jsonrpc":"2.0","id":1,"method":"zyn_status"}' } : { method });
        response = await mod.onRequest({ request, env, params: { path } });
      } finally { globalThis.fetch = real; }
      assert.equal(response.status, 404, `${label} /${path.join('/')}`);
      assert.equal(called, false, `${label} /${path.join('/')} reached nothing`);
    }
  }
});
