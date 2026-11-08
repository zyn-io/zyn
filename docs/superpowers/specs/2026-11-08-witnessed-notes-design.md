# Witnessed notes: offline payments (design)

Date: 8 Nov 2026. Status: built behind `objectvm::witness_from` (`u64::MAX` on
26460, 212 and every chain id but the devnet 7), not deployed. Revised the same
day after the pre-rollout review (C-1: claims settle after the term, capped per
nullifier; C-2: the node's doors refuse witness ops before activation without
journalling them). Code: `objectvm/src/witness.rs`,
`zynzapd/src/witness.rs`, `zynzapd/src/bin/zyn-witness.rs`, Nap `src/offline.js`.

## The problem

Two people with phones and no internet want to pay each other in ZEC.zy (or
any asset a witness is bonded in). Nothing offline can stop a payer from
spending the same note twice: two recipients who never meet cannot compare
notes. Something both of them trust has to see every spend of the note before
it is accepted. Today that is the sequencer, which is online by definition.

A **witness** takes the sequencer's place for one job only: it refuses to
countersign a nullifier twice. It runs on a device that is present at the
payment, such as a merchant's phone. It does not need a connection to the chain.

## What is already there

The design reuses the ledger's existing rules:

| Existing | Used for |
|---|---|
| Signed intents, epoch windows (S12) | Offline intents are store-and-forward. The frame's `valid_until_epoch` is the lock's expiry |
| Required authorities (S14) | The payer signs the frame. The witness quorum's countersignatures travel inside the intent and the VM checks them (see "Why the cosign is inside the intent") |
| Spends consume notes by nullifier | The witness's state is a set of nullifiers |
| Rejection receipts (S3) | A second spend of a nullifier is a recorded refusal at sync |
| Encumbrance without moving (`PlaceOffer`) | A lock is an encumbrance. The note stays in `live` and stays the owner's |
| Forced inclusion (`ZYF` memos) | A queued intent the operator ignores can be forced in through Zcash like any other |

## Rules (ops 80–85)

1. **`WitnessBond`**: an operator account bonds a witness set `W = (keys, k)` in one
   asset, funded from its own notes. It needs `1 ≤ n ≤ 7` ed25519 keys, sorted and
   unique, and `2k > n`, so any two quorums share a key. The bond is kept until
   `until_epoch`. A second `WitnessBond` for the same `W` tops it up and can only
   extend `until_epoch`, and is refused while claims are recorded against the
   bond (moving the term would move their settlement).
   `witness_id = H("objectvm.witness.set.v1" ‖ k ‖ n ‖ keys)`.
2. **`Lock`**: while online, the owner encumbers notes to `W` until
   `expires_at_epoch`. Each note *declares the nullifier it will be spent under*.
   The asset must be the bond's asset, and `expires_at_epoch + CLAIM_WINDOW ≤ bond.until`.
   A listed note cannot be locked, and a declared nullifier cannot be reused.
3. **`Unlock`**: the owner alone, and only after `expires_at_epoch`. The notes
   become ordinary notes again. Nothing moves.
4. **`WitnessedSpend`**: spends locked notes of one owner under one witness.
   - Every input uses its declared nullifier.
   - Every output is locked again to `W`, with the earliest expiry of the
     inputs and a nullifier declared by its future owner.
   - A quorum certificate (≥ k distinct key signatures) covers
     `cosign = H("objectvm.witness.cosign.v1" ‖ chain ‖ W ‖ nullifiers ‖ body_digest)`,
     where `body_digest` hashes the whole intent except the certificate.
   - The VM records `nullifier → (W, body_digest, amount, commitment, owner)`
     for each input.
5. **`ClaimEquivocation`**: a recipient presents a witnessed spend that cannot
   apply, because one of its nullifiers was already retired by a witnessed spend
   with a *different* body digest, and its certificate is valid. Two quorum
   certificates over one nullifier and two bodies are proof that a witness key
   signed twice. The claim has two steps, both this op:
   - **Recorded, in the term** (`epoch ≤ bond.until`). The body must be one the
     chain would have taken but for the conflict: every input is a note locked
     to `W` or one a witnessed spend of `W` retired (same commitment, same
     owner as the body's spender), and the body passes `check_shape` against
     what the chain recorded those inputs held, so its outputs conserve value
     in the bond's asset. The claim asks `want`: the claimant's outputs in the
     body, at most the recorded value of the conflicting inputs. `payout` must
     name exactly that (S4), and nothing is paid yet (receipt
     `EquivocationClaimed`). Each `(body, claimant)` is recorded once; the
     body's spender cannot claim on it.
   - **Settled, after the term**, once, for every claim on the bond together
     (`witness::settlement`), at the first claim or release after
     `until_epoch`. Each conflicting nullifier backs at most the value it held
     *across all claims*: a claim's demand on it is `min(want, value)`, and
     when the demands on one nullifier add up to more than its value each is
     cut to its share. A claim gets at most `want` in all. If the results add
     up to more than the bond holds, each is cut to its share of the bond.
     Rounding is down. The awards leave the bond and are held for the
     claimants (counted with the bonds for conservation).
   - **Collected, after the term**: the same op again, with `payout` exactly the
     award (receipt `EquivocationPaid`). A share can round to nothing.

   So the order claims arrive in decides nothing, a victim cannot be
   front-run into "the bond is spent", and the bond pays out at most the value
   of the notes its quorum certified twice, however many bodies it signed.
6. **`ReleaseBond`**: after `until_epoch`, the claims settle first and the
   operator takes back what they leave. This prunes the bond's retired records,
   so the state stays bounded; awards stay until collected. A bond the claims
   empty closes when the first award is collected.

The guard: while a note is locked, the only intent that may consume it is a
`WitnessedSpend`, and no other intent may use a declared nullifier. The guard
is one check in `apply`, over the same input list `Op::retired()` publishes,
so it covers every input-consuming op, including ones added later. `PlaceOffer`
and `List` refuse a locked item.

### Why the cosign is inside the intent

S14 credentials sign `signing_payload`, which contains the whole intent:
amounts, owners and outputs. A witness that signed that would learn the
payment. The witness instead signs `cosign`. That contains the nullifiers and a
digest, and the digest hides everything else because every note commitment
carries a nonce. The VM verifies the quorum itself, deterministically
(ed25519 `verify_strict`), before anything mutates. `intent_authorities` is
the spender, so the payer still signs the frame under S12/S14.

### What the witness checks, and what that costs

A witness that countersigned any nullifier it was asked for could be
griefed. Anyone who has seen a published nullifier asks for it, and the
owner's note is frozen until expiry. So before it records anything, a witness
checks a `CosignRequest` (`objectvm::witness::verify_request`):
- the lock proof, against a snapshot root it holds;
- the settled hops that made any note received offline;
- the body, held to the chain's own `check_shape`;
- the owner's signature over `request_message(chain, witness, digest)`.

The price is privacy toward the witness. It sees the request: amounts,
recipients' account ids, and the lock's owner and commitment. It stores only
`nullifier → digest`. The other way to stop griefing is an owner signature
over the cosign message plus the lock proof, without the body. That reveals
the owner but not the payment, and it gives up the shape check. Which one
to use is the user's decision; the built default is the full check.

### Why nullifiers are declared

The VM cannot check that a nullifier derives from the owner's key (`zyn_vm::object`):
a spender chooses it. A witness keyed on nullifiers is only sound if each locked
note has exactly one nullifier it can be spent under. So the lock fixes it,
the same way a listing reserves its sale's nullifier (VM-3). This gives up no
privacy at tier 2: every spend intent already pairs a commitment with its
nullifier in the journal, which the operator reads.

### The proof package

A recipient checks a payment offline with:
- the payer's note opening: the recipient recomputes its commitment;
- the note's lock leaf, with a Merkle path to the witness section of a
  **snapshot root** the recipient already holds;
- the bond leaf, with its path, giving the witness keys, the bond size and `until`;
- for chained payments, every earlier hop;
- the intent. The recipient checks that it conserves value, that their output opens
  to the amount asked with their own declared nullifier, that the witness
  certificate verifies, and that the payer's frame signature verifies.

A snapshot root is the state root of a seal at an epoch divisible by
`SNAPSHOT_EVERY` (360, about an hour at 10 s epochs). At those seals the VM
keeps a copy of the lock leaves. The node serves proofs from that copy, and it
serves the last 168 snapshot roots (`zyn_witnessRoots`). A lock proven at any
snapshot after it was made stays valid until expiry: a locked note leaves only
through the witness or through `Unlock` after expiry. So an old snapshot is
enough. The copy is not committed. It is a copy of sealed state and affects no
transition. Committing it would also move the root of the very seal it was
taken at, and the node checks that root right after sealing (S7).

## Threat model

| Who | Can | Cannot |
|---|---|---|
| Payer | Sign two spends of one note | Get both countersigned by an honest witness quorum; spend a locked note any other way before expiry |
| Witness (one key, honest quorum) | Refuse service; read the requests it is sent (amounts, recipients' ids) | Keep more than nullifier and digest by design; sign a spend the payer did not sign |
| Stranger near the witness | Send it requests | Get a nullifier recorded: only an owner-signed spend of a proven lock is |
| Witness quorum (dishonest) | Countersign a nullifier twice; sign extra bodies over a nullifier it double-signed, to share in that nullifier's value | Do it without leaving proof (the second recipient claims the bond); make one nullifier pay out more than its note held; take the bond back before claims settle |
| Recipient | Refuse or delay sync | Change the intent: the payer's signature and the certificate both cover it |
| Operator | Read amounts (tier 2, as today); censor | Apply a spend without a valid certificate; censor without a `ZYF` refusal record |
| Anyone | Submit a queued intent | Use a lock's declared nullifier to block the note (the guard refuses it) |

## Gaps (stated, not solved)

1. **Two people with no witness.** Without a device that both trust, nothing
   stops a double spend offline. Nap refuses to accept a payment without a valid
   certificate from a bonded witness. A payer and recipient can name either
   party's own phone as the witness, but a witness controlled by the payer
   protects nobody, and the bond is then the payer's own.
2. **Witness equivocation.** The bond limits the loss, and it does not prevent it.
   - The bond insures recipients against a witness key that signs twice by
     accident (a phone restored from a backup, two shop devices that lost
     sync). It does not fully insure against an operator who equivocates on
     purpose: such an operator holds the keys, and can sign any number of
     extra bodies over a nullifier it double-signed, paying accounts of its
     own. Those claims share that nullifier's value with the real victim's, so
     the victim's award is diluted. They cannot take more than the note held,
     and cannot reach the rest of the bond. A wallet that shows the bond
     must say it insures against a witness that signs twice by accident (Nap:
     a follow-up for the Nap stream).
   - A bond smaller than the value claimed against it pays every claim its
     share, settled after the term, whatever order the claims came in. Nap
     shows the bond size inline.
   - Settlement runs over every claim on the bond in one step, so its cost
     grows with the number of claims. Each claim is a signed intent through
     the door's per-account limits.
   - In a chain A→B→C, the bond pays the recipient of the hop that was
     double-signed (B). C's recourse is to B, outside the chain.
   - `2k > n` stops two disjoint quorums from each signing honestly once
     without sharing state.
3. **Expiry races.** After `expires_at_epoch` the owner can `Unlock`. That
   needs no witness, so a payer can unlock and spend a note they already paid
   away offline. The VM accepts a witnessed spend after expiry for as long as
   the note is still locked. The rule for recipients is to sync before expiry.
   - Nap shows "Sync before epoch N" on every received payment.
   - Nap refuses a payment whose lock expires within `MIN_MARGIN` epochs of the
     recipient's latest known epoch.
   - A spend lost to an `Unlock` is not equivocation. It cannot be claimed
     against the bond, because the witness did nothing wrong.
4. **Fresh locks.** A lock made after the recipient's last sync is not under
   any root the recipient holds. Nap says so and asks the recipient to sync once.
5. **The witness only signs.** It does not check that a body conserves value, so
   a malformed body still burns its nullifier at the witness. Only the payer
   loses by that: the note can then be spent only by that body, until expiry.

## User decisions (defaults set in code)

- `CLAIM_WINDOW = 8_640` epochs (about a day).
- `SNAPSHOT_EVERY = 360`, `RECENT_SNAPSHOTS = 168`.
- `MAX_LOCK_EPOCHS = 241_920` (about 28 days).
- `MAX_WITNESS_KEYS = 7`.
- Whether a minimum bond exists. Default: none. Nap shows the bond.
- The activation epochs for 26460 and 212: `u64::MAX` until rollout.
