// Every /api request that goes on to a Solana node, Jupiter or the den is
// counted per address first (lib/limit.mjs); over the limit, 429 for the
// rest of the minute.
import { LIMITS, over, sweep } from '../../lib/limit.mjs';

export async function onRequest({ env, request, next, waitUntil }) {
  const what = new URL(request.url).pathname.split('/')[2];
  if (!Object.hasOwn(LIMITS, what)) return next();
  try {
    if (await over(env.CLAIMS, request.headers.get('cf-connecting-ip'), what)) {
      return new Response(JSON.stringify({ error: 'busy' }), {
        status: 429,
        headers: { 'content-type': 'application/json', 'cache-control': 'no-store', 'retry-after': '60' },
      });
    }
    if (Math.random() < 0.01) waitUntil(sweep(env.CLAIMS).catch(() => {}));
  } catch (e) {
    // D1 not answering: claims and moves fail on it anyway; the rest go on.
    console.error(`epeaky-access: limit: ${e?.message}`);
  }
  return next();
}
