// What the page needs: the den it answers, the amounts, the token's transfer fee.
// Kept for 5 minutes at the edge, so page loads do not each ask a Solana node.
import { amounts, rpc } from '../../lib/env.mjs';

export async function onRequestGet({ env, request, waitUntil }) {
  const cache = globalThis.caches?.default;
  const key = new Request(new URL('/api/config', request.url));
  const hit = await cache?.match(key).catch(() => null);
  if (hit) return hit;
  let fee = null;
  try {
    const mint = await rpc(env, 'getAccountInfo', [env.MINT, { encoding: 'jsonParsed' }]);
    const ext = mint?.value?.data?.parsed?.info?.extensions?.find((e) => e.extension === 'transferFeeConfig');
    if (ext) fee = ext.state.newerTransferFee.transferFeeBasisPoints;
  } catch { /* shown as unknown */ }
  const r = new Response(JSON.stringify({ den: new URL(env.DEN_URL).origin, amounts: amounts(env), mint: env.MINT, feeBps: fee }), {
    headers: { 'content-type': 'application/json', 'cache-control': fee == null ? 'no-store' : 'public, max-age=300' },
  });
  if (fee != null && cache) waitUntil(cache.put(key, r.clone()).catch(() => {}));
  return r;
}
