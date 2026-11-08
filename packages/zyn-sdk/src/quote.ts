// Pricing previews for pool swaps, pinned to `objectvm::market`.

const BPS_DENOM = 10_000n;

/// A pool as `zyn_market` lists it. Amounts are decimal strings of WAD integers.
export interface PoolRow {
  id: string;
  a: string;
  b: string;
  lp: string;
  reserve_a: string;
  reserve_b: string;
  fee_bps: number;
  shares: string;
}

export const netOfFee = (amount: bigint, feeBps: number): bigint => (amount * (BPS_DENOM - BigInt(feeBps))) / BPS_DENOM;

/// What `amountIn` would buy if it were the only order in the batch:
/// `net * y / (x + 2 * net)` for a seller of A. Other orders on the same side
/// lower it and orders on the other side raise it, which is why a swap carries
/// a minimum rather than a promise.
export function quoteAlone(pool: Pick<PoolRow, 'reserve_a' | 'reserve_b' | 'fee_bps'>, sellA: boolean, amountIn: bigint): bigint {
  const x = BigInt(pool.reserve_a), y = BigInt(pool.reserve_b);
  const net = netOfFee(amountIn, pool.fee_bps);
  if (net <= 0n) return 0n;
  return sellA ? (net * y) / (x + 2n * net) : (net * x) / (y + 2n * net);
}

/// The minimum to sign for, `slippageBps` below the quote.
export const withSlippage = (quote: bigint, slippageBps: number): bigint => (quote * (BPS_DENOM - BigInt(slippageBps))) / BPS_DENOM;
