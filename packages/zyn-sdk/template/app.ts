// A small static app on Zyn: public reads through the SDK, the holder's
// signature through Nap Connect. Nap builds and shows the swap itself; this
// page never sees a key. Build with `npm run build:template`.

import { ZynClient, NapConnect, formatAmount, hex, orderId, claimId, unhex, type PoolRow } from '../src/index.ts';
// @ts-expect-error plain JS, copied from apps/nap-connect
import { discover, connect } from './nap-connect.js';

const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
let client: ZynClient | null = null;
let nap: NapConnect | null = null;
let pools: PoolRow[] = [];

const say = (id: string, text: string) => { $(id).textContent = text; };
const fail = (id: string, e: unknown) => say(id, `Error: ${(e as Error).message}`);

$('load').addEventListener('click', async () => {
  try {
    const chain = Number($<HTMLInputElement>('chain').value);
    client = new ZynClient({ url: $<HTMLInputElement>('node').value, chain });
    const status = await client.status();
    pools = (await client.market<{ pools: PoolRow[] }>()).pools;
    say('status', `Chain ${status.chain}, epoch ${status.epoch}, ${pools.length} pool(s)`);
    $<HTMLSelectElement>('pool').replaceChildren(...pools.map((p) => new Option(`${p.id.slice(0, 8)}… (${formatAmount(BigInt(p.reserve_a))} / ${formatAmount(BigInt(p.reserve_b))})`, p.id)));
  } catch (e) { fail('status', e); }
});

// Must run from a click: Nap's window is a popup.
$('connect').addEventListener('click', async () => {
  try {
    const found = await discover();
    const entry = found[0];
    const connected = await connect(entry);
    nap = new NapConnect(connected.provider);
    nap.session = connected.session;
    say('session', `Account ${connected.session.account.slice(0, 12)}… on ${connected.session.network}`);
    $<HTMLButtonElement>('swap').disabled = false;
  } catch (e) { fail('session', e); }
});

$('swap').addEventListener('click', async () => {
  try {
    if (!nap || !client) throw new Error('Load pools and connect Nap first.');
    const sellA = $<HTMLSelectElement>('dir').value === 'a';
    const { order } = await nap.swap({ pool: $<HTMLSelectElement>('pool').value, sellA, amount: $<HTMLInputElement>('amount').value });
    say('result', `Order ${order.slice(0, 12)}… placed. Waiting for the batch to seal.`);
    // Proceeds appear as claims once the batch seals; ids derive from the order.
    const ids = [0, 1, 2].map((k) => claimId(unhex(order), k));
    const claims = await client.waitForClaims(ids.slice(0, 1), { timeoutMs: 90_000 });
    say('result', claims.length ? `Settled: ${claims.length} claim(s) waiting. Collect them in Nap.` : 'Not settled yet. Check Nap.');
  } catch (e) { fail('result', e); }
});

void hex; void orderId;
