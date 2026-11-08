// Epoch checkpoints shipped with the SDK (WAL-8), the same as Nap's
// (apps/nap-web/src/core.js EPOCH_CHECKPOINTS).
//
// The node's epoch decides how long a signature stays valid. A node that
// reports an epoch far ahead would get frames a relay could hold and land
// later, so the epoch is trusted only up to a checkpoint shipped here plus the
// time since: at the fastest an epoch can seal (the object node's floor,
// zynzapd::epoch_floor, one a second) and at most DRIFT epochs beyond the
// nominal 10 s. Nothing the node says moves this bound.

/// Per chain: an epoch the chain had not passed at `atMs`, read from each
/// chain's ZynScan (replay agreeing) on 8 Nov 2026. Refresh at each release
/// with `ops/epoch-checkpoint.sh`. Epochs are decimal strings, read with BigInt.
export const EPOCH_CHECKPOINTS: Readonly<Record<number, { epoch: string; atMs: number }>> = Object.freeze({
  26460: Object.freeze({ epoch: '2614', atMs: Date.UTC(2026, 10, 8, 14, 51, 3) }),
  212: Object.freeze({ epoch: '178263', atMs: Date.UTC(2026, 10, 8, 14, 51, 28) }),
});

/// The least real time between two seals the object node allows, in ms.
export const MIN_EPOCH_MS = 1_000;
const NOMINAL_MS = 10_000;
const DRIFT = 8_640n;
const SLACK = 360n;

/// The latest epoch the chain can be at, at `nowMs`, from `cp`. Throws on a
/// malformed checkpoint rather than trusting the node instead.
export function checkpointCeiling(cp: { epoch: string; atMs: number }, nowMs: number): bigint {
  if (!cp || typeof cp.epoch !== 'string' || !/^(0|[1-9]\d{0,19})$/.test(cp.epoch) || !Number.isSafeInteger(cp.atMs)) {
    throw new TypeError('an epoch checkpoint is { epoch: decimal string, atMs: integer }');
  }
  const elapsed = Math.max(0, nowMs - cp.atMs);
  const fastest = BigInt(Math.ceil(elapsed / MIN_EPOCH_MS));
  const nominal = BigInt(Math.floor(elapsed / NOMINAL_MS)) + DRIFT;
  return BigInt(cp.epoch) + (fastest < nominal ? fastest : nominal) + SLACK;
}
