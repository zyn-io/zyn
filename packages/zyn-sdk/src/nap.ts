// Nap Connect, from an app's side.
//
// Nap Connect does not sign payloads for you. A site asks Nap to *do*
// something (`zyn_swap`, `zyn_lendSupply`, ...); Nap builds the intent from
// its own view of the chain, shows the holder a card it draws itself, signs,
// and submits. The keys never leave Nap's origin. So there is no `Signer`
// backed by Nap: an app that needs the holder's signature on a specific
// payload cannot have it today. Use `RawKeySigner` for keys you own, and
// `NapConnect` for a holder's.
//
// The provider is what `apps/nap-connect/nap-connect.js` returns from
// `discover()` / `connect()`: an object with `request({ method, params })`.

export interface NapProvider {
  request(args: { method: string; params?: Record<string, unknown> }): Promise<unknown>;
}

export interface NapSession {
  account: string;
  network: string;
  chain: number;
  zcash: { network: string; address: string } | null;
}

/// Methods Nap serves to a connected site, from `apps/nap-web/src/connect-ops.js`.
/// A test checks this list against that file when it is present.
export const NAP_METHODS = [
  'nap_connect', 'nap_session', 'nap_disconnect', 'zyn_account', 'zec_getAddress', 'zec_pay',
  'zyn_nftOffers', 'zyn_nftItems', 'zyn_owed', 'zyn_nftBuy', 'zyn_nftList', 'zyn_nftCancel', 'zyn_nftRedeem',
  'zyn_curves', 'zyn_curveHoldings', 'zyn_curveCreate', 'zyn_curveBuy', 'zyn_curveSell', 'zyn_route', 'zyn_swap',
  'zyn_lendMarkets', 'zyn_lendPositions', 'zyn_lendSupply', 'zyn_lendWithdraw', 'zyn_lendOpen', 'zyn_lendRepay',
  'zyn_lendAddCollateral', 'zyn_lendRemoveCollateral', 'zyn_lendBid', 'zyn_lendInsure',
  'zyn_bridges', 'zyn_bridgeDeposit', 'zyn_bridgeWithdraw',
  'zyn_daoPass', 'zyn_daoPropose', 'zyn_daoVote', 'zyn_saleInfo', 'zyn_saleAccess', 'zyn_saleTickets',
  'zyn_burnMemo', 'zyn_saleCredit', 'zyn_buyTickets', 'zyn_claimItems', 'zyn_collect', 'zyn_mintOpen',
  'zyn_takeUpCredit', 'zyn_receiptHash',
  'zyn_poolInfo', 'zyn_poolNotes', 'zyn_poolDeposit', 'zyn_poolToZyn', 'zyn_poolWithdraw', 'zyn_poolSend',
  'zyn_paySchedules', 'zyn_payCreate', 'zyn_payOnce', 'zyn_payTopUp', 'zyn_payCancel',
  'zyn_programInfo', 'zyn_programView', 'zyn_programCall',
] as const;

/// A thin, typed wrapper over a Nap provider. It adds no authority: every call
/// is one Nap shows the holder a card for (a read answers without one).
export class NapConnect {
  readonly provider: NapProvider;
  session: NapSession | null = null;
  constructor(provider: NapProvider) {
    if (!provider || typeof provider.request !== 'function') throw new TypeError('not a Nap provider');
    this.provider = provider;
  }
  /// Must be called from a click: Nap's window is a popup.
  async connect(network?: string): Promise<NapSession> {
    const s = await this.provider.request({ method: 'nap_connect', params: network ? { network } : {} });
    this.session = parseSession(s);
    return this.session;
  }
  request<T = unknown>(method: string, params: Record<string, unknown> = {}): Promise<T> {
    return this.provider.request({ method, params }) as Promise<T>;
  }
  /// Swap through a pool. Returns the order id; proceeds arrive as claims once
  /// the batch seals. `amount` is a decimal string in the asset's units.
  async swap(p: { pool: string; sellA: boolean; amount: string; slippageBps?: number }): Promise<{ order: string }> {
    const r = (await this.request('zyn_swap', p)) as { order?: unknown };
    if (typeof r?.order !== 'string') throw new TypeError('Nap answered a swap without an order id');
    return { order: r.order };
  }
}

export function parseSession(s: unknown): NapSession {
  const o = s as Partial<NapSession> | null;
  if (!o || typeof o.account !== 'string' || !/^[0-9a-f]{64}$/.test(o.account) || typeof o.network !== 'string' || !Number.isSafeInteger(o.chain)) {
    throw new TypeError('Nap answered a session that is not {account, network, chain}');
  }
  return { account: o.account, network: o.network, chain: o.chain as number, zcash: o.zcash ?? null };
}
