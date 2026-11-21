// The official asset set, shipped with Nap (DECISIONS §66.16, WAL-6).
//
// Only an exact address here is badged "official" on a sign card. It is
// never taken from the RPC: a node that lists its own token under
// `eip155:1` must not get it badged ETH.zy. Each bridged id is
// `bridged_address(network, origin)` (zyn-vm/src/derive.rs), pinned here as
// hex and held to that derivation by tests/official.test.mjs; a lending
// receipt (`l…`) is official when its underlying is.

import { hex, unhex } from './object.js';
import { lendAsset } from './market.js';
import { safeName } from './typed-intent.js';

const ZEC = '0e212262cb35bf6e88bc7d0a52b60a5cc70c2859b65966a2557229d2ea469201';

/// Per chain: address → name.
export const OFFICIAL = Object.freeze({
  // Mainnet (26460): ZEC.zy, SOL.zy (§171), ETH.zy and BOLD.zy (§170).
  26460: Object.freeze({
    [ZEC]: 'ZEC.zy',
    '0f61f4340cd6a910ec8d7e73ef239569b83f16099e620786e71e7e7395c9f6df': 'SOL.zy',
    '9f5a2c088a0071ba7afcb2c74b9c7cc23f0f94c297d97aef68e50392c04acc6c': 'ETH.zy',
    'ddf2b7ecc2634e39a891a19020205ae26a87e9f753e492e03b84e7dc627f250f': 'BOLD.zy',
  }),
  // Testnet (212): devnet SOL and TESTZ, Sepolia ETH and BOLD, signet BTC.
  212: Object.freeze({
    [ZEC]: 'ZEC.zy',
    '9204324e0511b4d1a90d0ff36242f044e894e1b71489d47abd824df273092ad1': 'SOL.zy',
    'e2603fcc9394f107f98acd2d64a06a912a6a5f1576f604366805dcc8fba0c032': 'TESTZ.zy',
    '56737e143259c754d165074ad15058139bc0b116f5a22b2f3d50129a2a7a24a6': 'ETH.zy',
    '8c1a1b0616cef63250e9f5bab8b20908320cc47ead0f60215a229d34b5c93ac2': 'BOLD.zy',
    'c6f6c66bbf00d68b56ee785c01ef87c09180a12dfb51334292fb84d4b67d75f1': 'BTC.zy',
  }),
});

/// The official set for `chain`, with the lending receipts of each: a Map
/// of address → name. A chain Nap does not ship knows ZEC.zy only.
export function officialSet(chain) {
  const base = OFFICIAL[chain] || { [ZEC]: 'ZEC.zy' };
  const out = new Map(Object.entries(base));
  for (const [a, n] of Object.entries(base)) out.set(hex(lendAsset(unhex(a))), `l${n}`);
  return out;
}

/// Sign-card labels from the shipped set alone: `name(hex)` and
/// `official(hex)` as typed-intent.js `describe` takes them.
export function officialLabels(chain) {
  const set = officialSet(chain);
  return { name: (a) => set.get(a), official: (a) => set.has(a) };
}

const short = (a) => `${String(a).slice(0, 8)}…`;

// Only plain ASCII names are compared, and only after the one allowlist both
// Nap and the SDK use (`safeName`: NFKC, then [A-Za-z0-9 ._-], at most 32).
// A name outside it (a zero-width joiner, a Cyrillic or Greek look-alike) is
// no name at all, so a look-alike can never be compared past.
const fold = (s) => s.replace(/[ ._-]/g, '').toLowerCase();
/// Every official name on every chain, lending receipts included, with and
/// without `.zy`, folded as `looksOfficial` folds a name.
let lookalikes = null;
const officialNames = () => {
  if (!lookalikes) {
    lookalikes = new Set();
    const add = (n) => { lookalikes.add(fold(n)); lookalikes.add(fold(n.replace(/\.zy$/, ''))); };
    for (const chain of Object.keys(OFFICIAL)) for (const n of officialSet(Number(chain)).values()) add(n);
    for (const n of officialSet(-1).values()) add(n);
  }
  return lookalikes;
};

/// Whether a name someone else chose must not be shown: it is not a plain
/// ASCII name (`safeName`), or it is a `.zy` ticker, or it folds to an
/// official name or lending receipt name, with or without `.zy`.
export function looksOfficial(name) {
  const n = safeName(name);
  if (n === null) return true;
  if (/\.\s*zy$/i.test(n)) return true;
  return officialNames().has(fold(n));
}

/// The name Nap shows for `asset` (WAL-6): the shipped set's when it is
/// official, else `offered` (a launch ticker the node relayed) if it cannot
/// pass for an official coin, else the short address marked unverified.
export function displayName(chain, asset, offered, { zecAsset } = {}) {
  if (zecAsset && asset === zecAsset) return 'ZEC.zy';
  const set = officialSet(chain);
  if (set.has(asset)) return set.get(asset);
  if (typeof offered === 'string' && offered && !looksOfficial(offered)) return safeName(offered);
  return offered ? `${short(asset)} (unverified)` : undefined;
}

/// A bridged asset the node lists that Nap does not ship: never a `.zy` name.
export const unverifiedBridged = (asset) => `${short(asset)} (unverified bridged)`;
