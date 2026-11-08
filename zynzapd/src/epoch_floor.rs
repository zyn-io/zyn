//! The shortest an epoch can last: one number the node, the witness and Nap
//! all read (WAL-5).
//!
//! An epoch seals after `ZYN_EPOCH_SECS` or as soon as a full batch of
//! intents fills it. Offline, a witness or a recipient cannot ask the chain
//! for its epoch, so it bounds it from its own clock: the chain's epoch at
//! the last sync plus the time since, counted at the fastest an epoch can
//! seal. That is only a bound if the node holds it, so the object node never
//! seals by count sooner than [`min_epoch_secs`] after the last seal.
//!
//! The bound holds against an honest sequencer. A dishonest one could seal
//! faster; the sequencer is already trusted for ordering, so this asks
//! nothing new of it.
//!
//! Nap pins the same value (`apps/nap-web/src/offline.js` `MIN_EPOCH_MS`),
//! held to [`min_epoch_ms`] through `tests/data/offline-vectors.json`.

/// The fewest whole seconds of the node's clock between two seals by count.
pub fn min_epoch_secs(_chain_id: u32) -> u64 {
    2
}

/// The least real time between two seals that floor guarantees, in
/// milliseconds. The node's clock counts whole seconds, so two seals
/// `min_epoch_secs` apart on it can be one second less apart in real time.
pub fn min_epoch_ms(chain_id: u32) -> u64 {
    min_epoch_secs(chain_id).saturating_sub(1).max(1) * 1000
}
