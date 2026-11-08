# Standby sequencer and fencing — design (rung 3 groundwork)

Status: built on branch `infra-standby` (from `hardening` b8c44d8), not deployed.
DECISIONS §32.8 ("the replica is the seed of the standby"), BACKLOG "Milestones: the rung ladder".
Code: `zynzapd/src/standby.rs`, `zyn-standby`, `zyn-object-node`, `zyn-object-replica`.
Drill: `zynzapd/tests/standby_drill.rs`. Runbook: RUNBOOK §5h-bis.

## The problem

Contabo sequences mainnet 26460 alone. If it dies, the chain stops until someone rebuilds it by
hand. A standby fixes that, and it opens the one failure that is worse than a stop: two
sequencers. Two sequencers fork the chain. If both can reach the vault, both pay exits.

A fork can happen in three places, and each needs its own answer:

1. **The vault.** Two coordinators each get 2 of 3 custodians to sign. This is how money is lost.
2. **The followers.** Replicas, signers, ZynScan-style readers and wallets accept whichever history
   they are shown. Mirrors take a `PUT` from anyone who holds the token.
3. **The sequencers.** Both take intents and seal. Users see two states.

## The mechanism

### 1. The vault: one coordinator key per custodian (existing code, a procedure)

Each custodian answers only the coordinator keys in its `ZYN_CUSTODY_COORDINATORS`. With 3
custodians and a threshold of 2, if each custodian lists **exactly one sequencer coordinator key**
for the chain, two different keys can never both reach the threshold: that would take 4 custodians
(n < 2t). Promotion moves the key: the standby has its own coordinator key, and the old key is
replaced by the new one on at least two custodians before the standby anchors or pays.

This is the fence that protects money. It needs no new code and it does not depend on the old box
co-operating, so it holds when that box is dead, partitioned or compromised. It does depend on every
coordinator key that lives on the old box being rotated, including the bridges, `zyn-claim` and
`zyn-team-vote` where they share the vault. The runbook lists them.

**Merge-time (zyn-custody, not done here):** once CU-1 lets custodians see what they sign, a
custodian can also refuse an anchor transaction whose `ZYA` memo does not extend the last anchor it
co-signed, or that comes without a valid term signature. That would turn the procedure into a rule.

### 2. Terms and handoffs (new)

Sequencing passes from one key to another only by a **handoff**. A handoff is a record signed by a
*fence key*, which the operator holds and no sequencer holds:

```
zyn.handoff.v1 ‖ chain ‖ term ‖ from_epoch ‖ base_root ‖ base_seq ‖ anchor_root
              ‖ sequencer key ‖ previous handoff id ‖ issued_at ‖ signer ‖ signature
```

Term 0 is the history before any handoff. Term T continues from exactly the sealed epoch
`from_epoch − 1` (`base_root`, `base_seq`), and its first anchor must name `anchor_root` as its
`previous_root`. Handoffs chain by hash, one per term. A follower that holds a term's handoff refuses
a different one for the same term. Handoffs are public DA files: `chain-<id>/terms/term-<T>.bin`.

**Why a fence key and not a retire record from the old key:** the case that matters is the old box
being gone. A retire record needs its key. **Why not a lease file on the mirror alone:** mirrors are
untrusted. A file anyone with the token can write or delete does not fence anything, so the record
is signed and the lease (§4) only adds timing to it.

### 3. The sequencer signs its anchors (new)

A sequencer of term ≥ 1 signs every anchor id it publishes (`zyn.term-anchor.v1`), in
`chain-<id>/<epoch>/sequencer.bin` beside `anchor.bin`. A follower accepts an anchor at epoch `e`
only if it is signed by the key of the term in force at `e` (the latest handoff with
`from_epoch ≤ e`). Without that signature it is refused: that is the retired sequencer still writing
past the handoff. The same applies to a signature as the wrong term, by the wrong key, or for
another anchor. The replica also checks the base: replay must pass through `base_root` at
`from_epoch − 1`, including in the middle of an anchor's range.

**Why not commit the term into the anchor or the VM:** that is a consensus change. The anchor id
changes, so do the memo the custodians and replicas parse and the root rules, and it would need a
`u64::MAX` gate and a coordinated verifier migration. It would add nothing: the signature already
covers the anchor id, and followers judge it by the same deterministic rule. Leaving the VM alone
means old journals replay to the same roots by construction. The drill checks byte-identical
journals and state across a promotion.

### 4. The sequencer fences itself (new), with an optional lease

With `ZYN_FENCE_KEYS` set, `zyn-object-node` reads `term-<own+1>.bin` off its DA mirrors at start
and every `ZYN_FENCE_CHECK_SECS`:

- **A valid later handoff stops it for good:** the halt file, the alert, no intents, no seals, no
  anchors, no exit payments. Every restart honours the halt file. Junk or a forged handoff fences
  nothing.
- **The lease (`ZYN_FENCE_LEASE_SECS`, default 120 s):** the node takes intents, seals, anchors and
  pays only while the last check that *started* less than a lease ago got answers from
  `ZYN_FENCE_QUORUM` mirrors (default: all of them) and found no later term. The bridge pass waits
  too, so a refused credit cannot move the deposit cursor past its deposit.
- **A promoted node waits:** `zyn-standby promote` publishes the handoff, reads it back from every
  mirror, and only then sets `not_before = now + lease + margin`. Until then the new node takes
  nothing.

Why the two can never both seal, given the lease: the old node seals only inside a lease that began
with a check of its mirrors. The handoff is on every mirror before the new node's wait starts. Any
check that starts after that finds the handoff and fences. Any check that started before it covers
less than a lease, and the new node waits a lease plus a margin. Both sides measure durations on
their own clocks, so only clock *rates* need to agree, not their settings. One honest mirror is
enough: a mirror can withhold the handoff, but with the quorum at all mirrors the honest one
fences the old node. What remains is a node
that freezes between its gate check and the seal it then records (at most one seal). The custody
fence covers the money in that case, and the term rule makes the seal worthless to followers.

The lease trades liveness for that guarantee: with quorum = all mirrors, a mirror outage longer than
the lease pauses the chain. The pause is visible and ends on its own; no money is involved. Lease 0
keeps the fence-on-sight and drops the timing.

### 5. Followers remember what they verified (new)

`zyn-object-replica` keeps every anchor it verified (`ZYN_REPLICA_DIR/chain-<id>.seen`) and never
revises one. Before replaying anything it checks that the mirror's index still lists every verified
epoch at or below its top, unchanged. A different root, or an index that skips one to go past it, is
a second history and stops the replica (`DISAGREES`). An index that is only shorter is a mirror that
is behind, not a fork. Verified bundles are kept under `da/` and read from there, so overwriting a
mirror cannot change what this replica has already checked (32.7). The replica also now checks that
`anchor.bin` hashes to the id the index lists.

## Promotion

`zyn-standby promote` takes the replica's verified copy (`ZYN_REPLICA_DIR`) and:

1. reads the handoffs the replica holds, plus any newer ones on the mirrors;
2. replays every anchored epoch from genesis, exactly as a replica does. It checks each anchor's
   full checkpoint, the lineage, the term signatures and every held handoff's base. Optionally it
   adopts sealed epochs past the last anchor from the old box's recovered journal
   (`ZYN_EXTRA_JOURNAL`). It stops at the first epoch that was never sealed, and those intents are
   dropped;
3. scans Zcash from the last anchor's height for vault sends this history does not explain. This
   needs the vault viewing key and a Zebra node, and is required on 26460. Any unexplained send (an
   anchor whose bundle never reached a mirror, or an exit paid on its own) stops the promotion,
   because the standby would pay it again;
4. writes the data directory: the journals byte for byte (plaintext), the state, the anchor
   lineage, the pending sealed epochs with their snapshots, the published log, the DA copy and its
   index, the handoffs, and `chain-<id>.promoted`;
5. publishes the handoff to every mirror, reads it back, and sets `not_before`.

The node resumes from that directory at epoch `base + 1`, at `base_seq`, with the same root. Nothing
already sealed is re-sequenced. The first anchor of the new term covers the adopted epochs and names
the last anchor's root.

## What is off by default

- Fencing: off without `ZYN_FENCE_KEYS`. The node says so at start. With fence keys set it needs
  `ZYN_DA_MIRRORS`, and it refuses to start on a data directory holding handoffs without them.
- Devnet anchors (`ZYN_DEVNET_ANCHOR_EVERY`): refused with Zcash anchoring and on mainnet.
- Nothing here changes how the VM applies intents. No activation constant is needed.

## Added on `infra-operators` (8 Nov)

- **Mirror tokens rotate before a promotion.** The old box holds a PUT token for every
  mirror. `zyn-standby promote` (and `check-mirrors`) needs `ZYN_DA_MIRRORS_RETIRED`
  and proves each mirror now refuses the old token and takes the new one.
- **Handoffs are written once.** `zyn-mirror` keeps `chain-<id>/terms/` append-only:
  the same bytes again are a retry; anything else is HTTP 409. No token can replace or
  blank a handoff.
- **Only a 404 is clear.** In the fence judge, a 200 that does not decode and verify as
  the next term's handoff is `Unknown`, so it never renews the lease.
- **The latest term, out of band.** `ZYN_FENCE_TERM=<term>:<handoff id>` in a replica,
  node or `zyn-standby`: a follower holds that handoff, with that id, or follows nothing;
  a node below it refuses to start. A mirror that loses a handoff cannot roll anyone
  back to term 0.
- **Vault spends by nullifier, failing closed.** The promotion's Zcash scan matches every
  revealed nullifier against the vault's note trees (`ZYN_VAULT_NOTES`) and the notes
  paid during the scan, so an exact spend with no change is found. A transaction in range
  that does not parse, or a block that cannot be read, stops the promotion.
- **The standby's own custody tunnels**, idle until promotion: `ops/standby-tunnels.sh`,
  RUNBOOK §5h-quater.
- **Backups of what the DA does not carry**, and the note trees restored and checked
  against Zcash instead of rebuilt: RUNBOOK §5h-ter.

## Limits

- The old sequencer's unanchored epochs are lost unless its disk is recovered (`ZYN_EXTRA_JOURNAL`).
  Intents in its open epoch are always lost and must be resubmitted. A holder's frame applied there
  can be applied once on the new term.
- Files the DA does not carry: the deposit-address register (`chain-<id>.issued`), attributions,
  exit reveals (`ZYN_EXIT_REVEALS`), watched deposit codes and the vault note trees. The trees
  rebuild from vault birth, which can take hours; the rest are copied from a backup. See the runbook.
- The vault-send scan is only as complete as the note trees it is given: a note the trees
  never held (trees older than the scan start are refused) cannot be recognised when spent.
- Mirrors allow overwrites. Followers that keep a copy are safe. A follower without one must use
  `ZYN_REPLICA_DIR`.
- Custodians do not check terms yet (merge-time, above).

## Added on `infra-fix-engine` (8 Nov, pre-rollout review S-1 to S-8)

- **A promotion follows payments it did not make (S-1).** A vault send is
  explained only by what its own transaction says: an anchor memo this history
  holds, or a `ZYX` memo naming the exits it pays (spend-policy addendum). A
  payment out of the vault with no `ZYX` memo stops the promotion, even riding a
  held anchor. Exits the rebuilt state still owes that a scanned payment names
  go into the new directory's `exits-inflight` with the raw transaction, so the
  new node settles them (or releases them once expired unseen) instead of paying
  again. The scan starts no later than the anchor before the oldest owed exit.
- **Heights from the standby's own Zebra (S-2).** Each in-range anchor's txid is
  looked up, must be the vault's and carry that anchor's memo; the index's txid
  and height explain nothing. Replicas remember each anchor's txid and height
  (`chain-<id>.seen`, five fields) and a change is a second history.
- **The rotation, waited out (S-5).** `ZYN_STANDBY_ROTATED_AT` (required to
  promote on 26460): the scan runs only once Zcash is past it by the expiry delta
  and the confirmation depth, and refuses while the mempool holds a vault spend.
- **Never shorter (S-6).** A replica's kept index is everything it verified; it
  never attests below that; `plan` refuses a kept index that ends before `Seen`.
- **A lease that sleeps does not hold (S-7).** The lease counts the longest of
  `Instant`, the clock that runs through suspend (CLOCK_BOOTTIME on Linux,
  CLOCK_MONOTONIC on macOS) and the wall clock.
- **The cap, not the setting (S-8).** No node may run a lease above
  `MAX_LEASE_SECS` (600 on 26460, fixed; `ZYN_FENCE_MAX_LEASE_SECS` elsewhere),
  fence checks run at least every 20 s, and a promotion waits the larger of the
  two plus its margin.
- **Mirrors (S-4).** A handoff is written only if it is that chain's and term's,
  signed by a fence key the mirror holds (`ZYN_FENCE_KEYS` on the mirror; none: no
  handoffs). Replicas publish attestations with `ZYN_MIRROR_ATTEST_TOKEN`, which
  writes nothing else.
- **Backups (S-3).** Signed by the box that made them (`ZYN_BACKUP_SIGN_KEY`),
  verified against a pinned signer before anything opens; `zyn-restore into`
  never moves the bridge cursor past the promotion's own (written from the base
  anchor's height).
