import all from '../../nap-web/public/config.json' with { type: 'json' };

/// Nap's entry for a network (rpcUrl is what pages call). Phase 1 pages use testnet.
export function networkConfig(name = 'testnet') {
  const found = (all.networks || []).find((n) => n.id === name);
  if (!found) throw new Error(`No network called ${name}`);
  return found;
}

/// ZynScan's host. Its links add `?network=testnet` to pick the chain and put a
/// lock's id in the fragment (`#/lock/<id>`) so it stays out of server logs.
export const SCAN_URL = 'https://zynscan.pages.dev';
