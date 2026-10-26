import all from '../../nap-web/public/config.json' with { type: 'json' };

/// Nap's entry for a network (rpcUrl is what pages call). Phase 1 pages use testnet.
export function networkConfig(name = 'testnet') {
  const found = (all.networks || []).find((n) => n.id === name);
  if (!found) throw new Error(`No network called ${name}`);
  return found;
}
