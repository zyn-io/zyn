// Identities derived by hashing, pinned to `zyn-vm` and `objectvm::market`.

import { sha256 } from '@noble/hashes/sha2.js';
import { concat, hex, u16be, u32be, utf8, h32, type Bytes32Like } from './bytes.ts';

/// `hash_leaf`: SHA-256 over a 0x00 domain byte and the body. The prefix keeps
/// a leaf from colliding with an interior node of the same bytes.
export function leaf(...parts: Uint8Array[]): Uint8Array {
  return sha256(concat(Uint8Array.of(0), ...parts));
}

export const id = (domain: string, ...parts: Uint8Array[]) => leaf(utf8(domain), ...parts);

export const VM_NAME = 'objectvm';
export const VM_VERSION = 1;

/// Which program a signature is bound to: `leaf("zyn.vm.v1" || name || u16 version)`.
export const vmId = (name = VM_NAME, version = VM_VERSION): Uint8Array =>
  leaf(utf8('zyn.vm.v1'), utf8(name), u16be(version));

/// A program named by the VM: `leaf("zyn.program.named.v1" || u32 len || name)`.
export const namedProgram = (name: string): Uint8Array =>
  leaf(utf8('zyn.program.named.v1'), u32be(name.length), utf8(name));

/// Every named rule objectvm implements, by the name `zyn-vm/src/program.rs`
/// gives it. A test checks this list against the Rust file.
export const PROGRAM_NAMES = [
  'private-transfer', 'amm-swap', 'add-liquidity', 'remove-liquidity', 'withdraw', 'settle-exit',
  'register-viewing-key', 'deposit', 'place-offer', 'cancel-offer', 'take-offer', 'claim',
  'launch-create', 'launch-commit', 'configure-fees', 'register-collection', 'mint-item',
  'redeem-item', 'sale-open', 'dao-configure', 'dao', 'sale-tickets', 'sale-close', 'sale-draw',
  'sale-claim', 'sale-open-mint', 'sale-mint', 'sale-vouchers', 'bridge-register', 'lend-list',
  'lend-prices', 'lend-supply', 'lend-withdraw', 'lend-open', 'lend-repay', 'lend-collateral',
  'lend-bid', 'lend-insure', 'curve-create', 'curve-trade', 'configure-curves', 'route',
  'pay-create', 'pay-manage', 'pay-once', 'pay-refund', 'pay-clock', 'pay-fund',
] as const;
export type ProgramName = (typeof PROGRAM_NAMES)[number];

export const PROGRAM: Readonly<Record<ProgramName, string>> = Object.freeze(
  Object.fromEntries(PROGRAM_NAMES.map((n) => [n, hex(namedProgram(n))])) as Record<ProgramName, string>,
);

/// The rules for programs (`objectvm::programs`), named in objectvm rather
/// than in `zyn-vm/src/program.rs`. A call's rule is not here: it is
/// `callProgram(code)`, the code the target runs.
export const PROGRAM_RULE_NAMES = ['program-deploy', 'program-fund', 'program-admin'] as const;
export type ProgramRuleName = (typeof PROGRAM_RULE_NAMES)[number];
export const PROGRAM_RULES: Readonly<Record<ProgramRuleName, string>> = Object.freeze(
  Object.fromEntries(PROGRAM_RULE_NAMES.map((n) => [n, hex(namedProgram(n))])) as Record<ProgramRuleName, string>,
);

/// Every rule an op names by default: the VM's and the programs'.
export const RULE: Readonly<Record<ProgramName | ProgramRuleName, string>> = Object.freeze({ ...PROGRAM, ...PROGRAM_RULES });

const ACCOUNT_DOMAIN = utf8('zyn.account.v1');

/// The account an Ed25519 key controls: `sha256("zyn.account.v1" || scheme || len || key)`.
export const accountOf = (publicKey: Uint8Array): Uint8Array =>
  sha256(concat(ACCOUNT_DOMAIN, Uint8Array.of(1), u32be(publicKey.length), publicKey));

/// Byte order, as Rust compares `[u8; 32]`.
export function compareBytes(a: Uint8Array, b: Uint8Array): number {
  for (let i = 0; i < Math.min(a.length, b.length); i++) if (a[i] !== b[i]) return a[i] - b[i];
  return a.length - b.length;
}

const B = (v: Bytes32Like) => h32(v);
export const poolId = (a: Bytes32Like, b: Bytes32Like): Uint8Array => {
  const [x, y] = [B(a), B(b)];
  return compareBytes(x, y) <= 0 ? id('objectvm.pool.v1', x, y) : id('objectvm.pool.v1', y, x);
};
export const lpAsset = (pool: Bytes32Like) => id('objectvm.lp.v1', B(pool));
export const tokenOf = (creator: Bytes32Like, nonce: Bytes32Like) => id('objectvm.token.v1', B(creator), B(nonce));
export const orderId = (trader: Bytes32Like, nonce: Bytes32Like) => id('objectvm.order.v1', B(trader), B(nonce));
export const commitId = (buyer: Bytes32Like, nonce: Bytes32Like) => id('objectvm.commit.v1', B(buyer), B(nonce));
export const liquidityId = (provider: Bytes32Like, nonce: Bytes32Like) => id('objectvm.liquidity.v1', B(provider), B(nonce));
/// The claim a source (an order, a commit, a liquidity id) leaves behind.
export const claimId = (source: Bytes32Like, k: number) => id('objectvm.claim.v1', B(source), Uint8Array.of(k));
export const lendSource = (owner: Bytes32Like, nonce: Bytes32Like) => id('objectvm.lend-src.v1', B(owner), B(nonce));

const DERIVE_DOMAIN = utf8('zyn.derive.v1');
const ADDRESS_SCOPE_V1 = concat(utf8('zynzap'), Uint8Array.of(0, 2));

/// `zyn_vm::derive`: SHA-256 over the domain and length-prefixed parts.
function deriveAddress(scope: Uint8Array, namespace: Uint8Array, seeds: Uint8Array[]): Uint8Array {
  const parts = [DERIVE_DOMAIN, u32be(scope.length), scope, u32be(namespace.length), namespace, u32be(seeds.length)];
  for (const s of seeds) parts.push(u32be(s.length), s);
  return sha256(concat(...parts));
}

/// The asset address of item `serial` of a collection.
export const itemAsset = (collection: Bytes32Like, serial: number): Uint8Array =>
  deriveAddress(ADDRESS_SCOPE_V1, utf8('item'), [B(collection), u32be(serial)]);

/// The address of an asset bridged from another chain (§146).
export const bridgedAsset = (network: string, origin: Uint8Array = new Uint8Array(0)): Uint8Array =>
  deriveAddress(ADDRESS_SCOPE_V1, utf8('bridged'), [utf8(network), origin]);
