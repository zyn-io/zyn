# Custodian spend policy — design (CU-1)

Status: **built 8 Nov 2026** on branch `infra-spend-policy` (tasks 1–11, and the round-2
additions below; not deployed). Where the build differs from this text, see "As built" at the
end. Audit finding CU-1 (31 Oct 2026); CU-2 (signed requests, now bound to a chain and a vault,
over hello-proven connections) is built and is a prerequisite. Revised 31 Oct after the red
team's review (section "Red-team review").

## The problem

A custodian signs whatever 32-byte sighash and randomizers it is sent (`custodian.rs` round one
takes `sighash` and `alphas`; the treasury, Solana and Bitcoin paths take an opaque message). It
never sees the transaction. So whoever controls the coordinator — the mainnet node on Contabo —
can build a transaction that pays the whole vault to itself and get two custodians to sign it. The
2-of-3 threshold protects the key against theft; it does not protect the vault against its
coordinator. CU-2 narrowed "whoever reaches the port" to "whoever holds the coordinator key", but
that key lives on the same host as the node.

Goal: a custodian signs a spend only if, from the transaction itself, it can see where the money
goes, and that outflow is inside limits it enforces on its own. A compromised coordinator can then
take at most the daily cap, and anything above it needs people at two custodians to approve.

## What a custodian computes, not receives

The rule behind every step: **the custodian computes what it signs.** It never accepts a sighash, an
alpha or a message digest from the coordinator; it accepts the transaction's parts and derives them.

### Wire (new ops, alongside the old ones during rollout)

`OP_SPEND_ROUND1 = 9`, `OP_SPEND_ROUND2 = 10`, inside the CU-2 signed envelope (which already names
the chain and the vault id).

Round one carries a **spend request**:

```text
version u8
network u8                      0 mainnet, 1 testnet
kind u8                         0 exit payout, 1 anchor
envelope                        consensus branch id u32, expiry height u32, pool u8 (Orchard | Ironwood)
transparent outputs             count u16, (value u64, script len u16, script bytes)*
orchard bundle (PCZT fields)    flags, value_sum, anchor, actions*:
                                  cv_net, spend{nullifier, rk, alpha, recipient, value, rho, rseed,
                                  dummy_sk?, witness?}, output{cmx, ephemeral_key, enc_ciphertext,
                                  out_ciphertext, recipient, value, rseed, ock?, user_address?}, rcv
```

These are the fields of `orchard::pczt::Bundle` (orchard 0.15.5) the coordinator already holds
after `payout::build` and `finalize_io` (payout.rs:274, :610), **minus the spend's `fvk` field**:
the wire has no place for a viewing key, and the custodian builds every `Spend` it parses with
`fvk = None`, so `verify_rk`, `verify_nullifier` and change detection can only ever use the
custodian's own `ZYN_CUSTODY_VAULT_FVK` (passed as `expected_fvk`). A request that tries to carry
one is not decodable. The `pczt` crate is not in the tree today; rather than add it for its
container format, encode the fields with the same length-prefixed helpers as `custody_net.rs` and
rebuild them with `orchard::pczt::{Bundle, Action, Spend, Output}::parse` (orchard
src/pczt/parse.rs). If a later `pczt` release matches our `zcash_primitives`, switch the encoding to
`Pczt::serialize` and strip `fvk` before parsing; the checks do not change.

Proofs and the binding signature are not sent: the custodian does not need them to know what it
authorises, and the coordinator still adds them after aggregation.

Round two is unchanged in shape (one `SigningPackage` per signed action) but the custodian checks
each package's message against the sighash **it computed**, not one it was sent.

### Checks in round one, in order, all fail closed

1. **Parse** the request with the existing bounds (`MAX_ACTIONS`, `MAX_FRAME`). Every `Spend` is
   parsed with `fvk = None` (see Wire).
2. **Rebuild the transaction** the way `Payout::sighash` does (payout.rs:574): extract effects from
   the parsed bundle, `TransactionData::from_parts` (v5, Orchard) or `from_parts_v6` (Ironwood), and
   compute the ZIP-244 sighash with `signature_hash(.., SignableInput::Shielded, ..)`. This is the
   only sighash the custodian will sign. Move the rebuild into a function both sides call, so they
   cannot drift.
3. **Find the actions it signs.** For each action, `Spend::verify_rk(Some(&vault_fvk))` (orchard
   src/pczt/verify.rs:140), always with the custodian's own FVK. The ones that verify are vault
   spends and get a nonce each, with the alpha read from the spend; every other spend must be a
   dummy: it carries `dummy_sk`, and `verify_nullifier(None)` plus `value == 0`.
4. **Open every note — before anything is classified.** For each vault spend,
   `verify_nullifier(Some(&vault_fvk))` (:103) binds the stated note (recipient, value, rho, rseed)
   to the nullifier the chain will see. For **every** output, change included,
   `verify_note_commitment` (:167) binds the stated recipient and value to the `cmx` the chain will
   see. `verify_cv_net` (:55) binds each action's value commitment to those values. An output the
   custodian cannot open is refused: there is no "unknown output". In code this is a type: the
   check returns `VerifiedOutput { recipient, value }` and step 5 takes only `VerifiedOutput`s, so
   no path can classify an output whose commitment was not checked (a stated `recipient = vault`
   over a `cmx` committing to an attacker's note would otherwise score as change).
5. **Classify outputs.** A `VerifiedOutput` to one of the vault's own addresses
   (`vault_fvk.scope_for_address`, external or internal) is change. Every other shielded output and
   every transparent output is **outflow**.
6. **Shape and fee.** The bundle may hold no more actions than it needs:
   `actions == max(2, vault spends, real outputs)` (Orchard's own minimum is 2; padding beyond the
   larger side is refused), so dummies cannot inflate the fee. Then
   `fee = Σ spends − Σ outputs − Σ transparent` must equal `zip317_fee(actions, transparent_outputs)`
   (payout.rs:264) exactly. **The fee is outflow**: it leaves the vault, to whoever mines the block,
   so it is added to the transaction's outflow for the caps, and also counted against its own daily
   fee cap.
7. **Kind.** `kind = anchor` must have zero outflow other than its fee and exactly one memo-bearing
   output to the vault (the anchor memo, checked with the existing `memo` parser). `kind = exit`
   may have outflow.
8. **Caps** (below): would this request, added to the ledger, stay inside every cap? If not,
   refuse unless approved. Nothing is recorded yet: the result is kept with the open request.
9. **Commit nonces and reply.** Recording happens in round two (below), when a share is released.

### Round two: record, then release

Round two re-checks the caps against the ledger as it is now (another request may have been
signed since round one), **records** the outflow (fsync), and only then returns the shares. A
round one that never reaches round two costs nothing, so a coordinator cannot fill the cap with
requests it never signs. A crash after the record and before the reply leaves an entry for shares
nobody received; the retry of the same payout carries the same approval digest (below) and the
same nullifiers, and is deduplicated against it, so the ledger does not run ahead.

### How the custodian opens outputs: the FVK, not the OVK

Trial decryption with the vault OVK only works for outputs the builder encrypted to that OVK, and
the builder is the untrusted coordinator. The PCZT route does not depend on its cooperation: the
plaintext note fields travel with the request, and `verify_note_commitment` proves they are what
the commitment on chain commits to. The custodian needs the vault **FVK** (for `verify_rk`,
`verify_nullifier` and change detection): `ZYN_CUSTODY_VAULT_FVK=<file>` naming `viewing.hex`
(0600, CU-4), which every DKG'd share directory already holds. Note CU-5: for the mainnet vault the
FVK is `ak ‖ 0 ‖ 0`, so this adds no new secret to the custodian hosts. `enc_ciphertext` and
`ephemeral_key` are not checked against the stated note: spendability is bound by `cmx`, so a
mismatch could only make an output unreadable to its recipient, not move money.

## Caps and the approval path

Environment, per custodian, required when the spend ops are enabled:

```text
ZYN_CUSTODY_MAX_TX_ZAT       largest outflow (outputs + fee) one transaction may carry
ZYN_CUSTODY_MAX_DAY_ZAT      largest outflow (outputs + fees) in any rolling 24 h
ZYN_CUSTODY_MAX_FEE_DAY_ZAT  largest total of fees in any rolling 24 h
```

Values are the user's decision. A starting point while the vault is small: per-transaction 5 ZEC,
per day 20 ZEC, fees 0.01 ZEC a day (ZIP-317 is 5,000 zat per action; a busy day of anchors and
exits is far below that). The node's exit batching must keep each payout under the per-transaction
cap (split the batch), or exits above it wait for approval.

Each custodian enforces its caps against what **it** signed. Any spend needs two custodians, and
each counts it, so with three custodians the vault can lose at most `3 × MAX_DAY / 2` in a day in
the worst case (the coordinator rotating which two it asks). Set the cap with that in mind.

**Approval digest.** A refusal over a cap logs one line per outflow (recipient, value), the fee, and
an **approval digest** — SHA-256 over a canonical, length-framed, type-tagged encoding, so no two
different requests share one:

```text
"zyn.custody.approve.v1"
chain u32 ‖ vault[32] ‖ network u8 ‖ kind u8 ‖ fee u64
nullifier count u32 ‖ (nullifier[32])*                     sorted ascending
outflow count u32 ‖ (outflow)*                             sorted by their encoded bytes
  outflow = tag u8 ‖ value u64 ‖ body
    tag 0 (Orchard/Ironwood): raw address[43]
    tag 1 (transparent):      script len u16 ‖ script bytes
```

All integers big-endian; every variable-length field carries its length; the tag fixes how the
body is read. The digest leaves out the per-build randomness (rseed, rcv, alpha, cmx), so it stays
the same when the coordinator retries the same payout. An operator who has checked the outflows
runs

```text
zyn-custodian approve <digest> [--hours 24]
```

which writes `<share-dir>/approvals/<digest>` (0600) with an expiry. A matching request is allowed
past the caps once; the file is consumed when round two records the request. Since the vault needs
two custodians, a large spend needs people at two hosts to approve it independently — the human
path is a quorum too.

## The outflow ledger

`<share-dir>/outflow.jsonl`, append-only, 0600, beside the share (the share directory is the one
place that already has to be private and backed up per host). One line per round two that
released shares:

```json
{"t":1761900000,"kind":"exit","nullifiers":["…"],"outflow":123456,"fee":10000,"digest":"…","expiry":3550000,"approved":false}
```

- **Rolling sums** of `outflow` and of `fee` over lines with `t > now − 86400`, **deduplicated**:
  lines with the same approval digest, or sharing any nullifier, count once, as the largest. At
  most one of them can ever confirm (they spend the same notes), and an honest retry has the same
  digest, so retries and crash-retries never eat the cap.
- Read in full at start and kept in memory; refuse to start (or to serve spend ops) if the file
  exists and cannot be read or parsed. A missing file is an empty ledger only on first start
  (`ZYN_CUSTODY_LEDGER_INIT=yes`); otherwise missing is refused, so deleting the file is not a way
  to reset the cap.
- Pruned of lines older than 7 days at start, by rewriting atomically (write + rename).
- **Reconciliation, where the host has a Zcash view** (Hetzner runs Zebra; the Air and WSL may
  not): a line whose `expiry` height has passed with none of its nullifiers on chain never moved
  money; it is marked `"lapsed"` and stops counting. A host without a view keeps counting it for
  24 h — conservative, and it cannot drift *below* what moved.

Ledgers differ between custodians only by which requests each signed, which is what each is
accountable for; the coordinator cannot make one run ahead with requests it never completes
(round one records nothing) or with retries (deduplicated).

## Treasury: an op allowlist

The treasury custodian signs an Ed25519 message that is a Zyn authorization payload. Same rule:
the request carries the **intent and its authorization fields** (chain id, vm id, valid-until
epoch, the encoded intent), and the custodian computes the payload with the same function the node
verifies with (`zynzapd::treasury::payload`), then signs that.

Allowed intents, everything else refused:

| Intent | Limit |
|---|---|
| `Transfer` of an item (amount exactly 1, asset in the collections listed in `ZYN_TREASURY_COLLECTIONS`) | at most `ZYN_TREASURY_MAX_ITEMS_DAY` per 24 h (the 333 claims) |
| Team vote on a proposal (zyn-team-vote) | none |
| Register the treasury's viewing key | once: refused if the ledger records one |
| `Transfer` of a fungible asset | refused unless approved, like a vault spend over the cap |

Decoding Zyn intents needs `swapvm`/`objectvm` types, which `zyn-custody` must not depend on
(it sits below them). So the custody crate gets a `Policy` trait —
`fn admit(&mut self, request: &SpendRequest | &MessageRequest, ledger: &Ledger) -> Result<Admitted, Refusal>`
— injected into `Custodian`, and the treasury policy lives in `zynzapd` next to the
`zyn-custodian` binary that installs it.

Solana and Bitcoin (testnet only today): the same trait; SOL decodes the transaction message and
checks the vault's transfers, BTC checks outputs against the vault's tweaked keys. Lower priority:
no mainnet funds sit behind those daemons.

## Rollout across Hetzner, the Air and WSL

The node and the three mainnet custodians must change together, as with CU-2, but this can be done
without a hard cut:

1. **Custodians, observe mode.** Ship custodians that speak both the old ops (1/2, bare sighash) and
   the new spend ops. With `ZYN_CUSTODY_POLICY=observe` they run every check on spend requests and
   log what they would refuse, but sign; old ops still work. Install on Hetzner, then the Air, then
   WSL (one at a time; one down still leaves a quorum).
2. **Node** sends the new spend ops for anchors and exits. Watch a week of observe logs: every
   anchor and exit should pass. Fix the node, not the policy, if one does not.
3. **Enforce.** `ZYN_CUSTODY_POLICY=enforce` on each custodian, then set
   `ZYN_CUSTODY_BLIND=refuse`: the old ops 1/2 are refused with "this custodian signs only spend
   requests it can read — update the coordinator". Do Hetzner first, then the other two.
4. **Treasury** custodians the same way, on their own schedule (they are brought up only for
   events).

Rollback at any step: set the custodian back to `observe` / allow blind ops; no key or address
changes.

## What stays trusted

- **Which exits are owed.** A custodian checks where money goes and how much, not that each payee
  is owed it by the ledger. A compromised coordinator can still pay itself up to the daily cap (or
  more with approvals obtained by deceiving operators). Closing that needs the custodian to check
  each outflow against an exit its own object-ledger replica has verified (a backing check on the
  object ledger, which today exists only for the retired account ledger, backing.rs); a follow-up.
- **The custodian hosts** and their operators: a host that is taken can sign anything with its own
  share; a quorum of taken hosts is the vault.
- **The FVK** on each custodian host (already there; see CU-5).
- **Zebra** is not consulted: a request spending notes that do not exist fails on chain, harmlessly.
- **Clocks** on the custodian hosts (the 24 h window), and the integrity of each `outflow.jsonl`.

## Task list

1. `zyn-custody/src/spend_request.rs`: `SpendRequest` type, encode/decode with bounds; property test
   round-trip; tests that a truncated or oversized request is refused.
2. Move the sighash rebuild out of `Payout::sighash` into `spend_request::sighash(&SpendRequest)`;
   `Payout::sighash` calls it. Test: both give the same sighash for a built payout (existing payout
   fixtures).
3. `Payout::to_spend_request(&Envelope, kind)` on the coordinator side. Test: request → rebuilt
   bundle verifies.
4. `spend_policy.rs`: checks 3-7 as pure functions over a parsed request and the custodian's own
   FVK, with `VerifiedOutput` as the only input to classification. Tests:
   `custodian_refuses_an_output_it_cannot_open`, `custodian_refuses_a_spend_of_a_note_that_is_not_the_vaults`,
   `custodian_refuses_a_dummy_with_value`, `custodian_refuses_a_fee_above_zip317`,
   `custodian_refuses_padding_beyond_the_actions_needed`, `the_fee_counts_as_outflow`,
   `a_change_output_whose_cmx_is_not_the_vaults_is_refused`,
   `a_request_cannot_carry_a_viewing_key`, `an_anchor_with_outflow_is_refused`,
   `change_to_the_vault_is_not_outflow`.
5. `outflow.rs`: the ledger (append, fsync, rolling sums of outflow and fee with dedup by digest and
   nullifier, prune, refuse when missing, `lapsed` marking). Tests:
   `a_retry_of_the_same_notes_counts_once`, `a_crash_retry_with_the_same_digest_counts_once`,
   `a_deleted_ledger_is_refused`, `the_rolling_window_forgets_after_24h`,
   `a_lapsed_spend_stops_counting`.
6. Caps and approvals: the canonical `approval_digest` encoding above, approval files with expiry,
   single use. Tests: `custodian_refuses_past_the_daily_cap_and_signs_with_an_approval_file`,
   `an_approval_is_used_once`, `an_expired_approval_is_ignored`,
   `two_outflow_sets_that_concatenate_alike_have_different_digests`,
   `the_daily_fee_cap_holds`.
7. `Participant::spend_round1/round2` with ops 9/10 in `custody_net.rs`; round one checks and keeps
   the verdict, round two re-checks the caps, records, then releases; round two checks against the
   computed sighash. Tests: the existing distributed round-trip, through the new ops; a round two
   with a different message is refused; `round_ones_never_signed_do_not_fill_the_cap`.
8. `Policy` trait and the observe/enforce/blind switches; `zyn-custodian` reads
   `ZYN_CUSTODY_VAULT_FVK`, `ZYN_CUSTODY_MAX_TX_ZAT`, `ZYN_CUSTODY_MAX_DAY_ZAT`,
   `ZYN_CUSTODY_MAX_FEE_DAY_ZAT`,
   `ZYN_CUSTODY_POLICY`, `ZYN_CUSTODY_BLIND`, and gains `approve`. Test: observe mode signs and logs
   a would-refuse.
9. Coordinator: `sign_all_with` sends spend requests (anchor.rs, object_exit.rs); exit batching
   splits payouts above `ZYN_CUSTODY_MAX_TX_ZAT` (node knows the cap from its own env). Test: a batch
   over the cap becomes two payouts.
10. Treasury policy in `zynzapd` (intent decode, allowlist, item cap) and the treasury request
    carrying the intent; zyn-claim and zyn-team-vote send it. Tests:
    `treasury_custodian_refuses_an_op_outside_its_list`, `treasury_item_transfers_stop_at_the_daily_cap`.
11. RUNBOOK: env, approval procedure, rollout steps above, and the log lines to watch.

## Red-team review (31 Oct, round 2)

The red team reviewed the first version of this design as an attacker. Each point and where it is
now handled:

| Attack | Change |
|---|---|
| The fee was not outflow: pad with dummies to the ZIP-317 ceiling and pay a colluding miner, with the caps showing nothing | Step 6: no padding beyond the actions needed; the fee counts as outflow and has its own daily cap |
| Approval digest over unframed concatenation could collide two outflow sets | Canonical encoding: type tags, lengths, big-endian, sorted; chain, vault, network, kind and fee included |
| Classifying change on the stated recipient before the commitment check | Step 4 runs `verify_note_commitment` on every output, change included, and classification takes only `VerifiedOutput` |
| A request-supplied `fvk` would make the attacker's spends "verify" as the vault's | The wire has no `fvk` field; every check passes the custodian's own FVK |
| Recording at round one: unsigned round ones fill the cap; crash-after-record makes ledgers drift | Record at round two, before release; dedup by approval digest and nullifier; optional `lapsed` reconciliation on hosts with Zebra |
| OVK trial decryption would depend on the builder | Kept the FVK + PCZT approach (no change) |

## As built (8 Nov 2026)

Code: `zyn-custody/src/spend_request.rs` (wire, shared sighash), `spend_policy.rs` (checks,
digest, approvals, caps, settings), `outflow.rs` (ledger), `custodian.rs` / `custody_net.rs`
(ops 9/10), `payout.rs` (`sign_spend_with`), `zynzapd/src/bin/zyn-custodian.rs`, and the node in
`anchor.rs` / `object_exit.rs`. Where it differs from the text above:

- **Ledger grouping is a clique cover, not "sharing any nullifier".** Transitive grouping
  undercounts: `{N1}`, `{N1,N2}`, `{N2,N3}` form one group counted once, yet the first and the
  last can both confirm, and a chain of such requests hides any amount. Each line now counts in
  the group of the smallest nullifier it spends; every line in a group spends that note, so at
  most one lands, and a retry (same notes) still counts once.
- **Approved lines do not count against the caps**, and a request whose digest matches an
  approved line in the window is that spend again (a crash retry after the approval file was
  consumed). A different spend of the same notes still counts.
- **The digest and the ledger name only spends and outputs with value.** Zero-value padding
  (and, in the restricted Orchard pool, the zero-value change-paired spends) carries random
  nullifiers and addresses per build; leaving it out keeps the digest stable across retries.
- **Shape depends on the pool.** With cross-address transfers disabled (Orchard under NU6.3)
  the builder puts every spend and every output in its own action, so the rule is
  `actions == max(2, spends + outputs)`; with them enabled (Ironwood) `max(2, spends, outputs)`.
- **Padding spends are opened with their own key.** With no `fvk` on the wire,
  `verify_nullifier(None)` cannot run; a dummy is checked with the viewing key derived from its
  own `dummy_sk`, and must have value 0.
- **Also refused:** an expiry height of 0 (never expires), a transparent script other than
  P2PKH/P2SH (byte for byte what the library writes), a value balance that is not the notes'
  sum, a request for the other Zcash network, a viewing key file that is not this share's vault.
- **The wire omits** the witness, `ock`, `user_address` and ZIP-32 paths (no check needs them);
  `enc_ciphertext`/`out_ciphertext` are fixed-size.
- **`ZYN_CUSTODY_BLIND` defaults to refuse under enforce** (allow under observe or off).
- **A mainnet custodian (chain 26460) with no policy does not start** unless
  `ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=yes-sign-anything-the-coordinator-sends`.
- **`outflow.created`** beside the ledger: once a ledger was created, a missing one is refused
  even with `ZYN_CUSTODY_LEDGER_INIT=yes`.
- **A clock that is not set, or behind the ledger's newest line, refuses every spend.**
- **Caps have low defaults** (1 ZEC per transaction, 2 ZEC a day, 0.01 ZEC fees a day) rather
  than being required; the values are the owner's.
- **The node** sends spend requests only with `ZYN_CUSTODY_SPEND_OPS=on`, and keeps each exit
  batch's gross amount within its own `ZYN_CUSTODY_MAX_TX_ZAT`.
- **Round 2 (8 Nov), closing what "What stays trusted" left:**
  - *Which exits are owed* is no longer the coordinator's word. Replicas sign attestations of
    the unpaid ZEC exits in their newest verified anchor's state (`exit_evidence::Attestation`,
    leaves `H(chain ‖ index ‖ amount ‖ destination)`); the request carries them and one claim
    per exit (index, gross amount, salt); the custodian matches every outflow to an attested
    exit by destination commitment and amount less its fee share, and refuses an exit already
    signed for in a payment that can still land unless the new one spends a note in common.
    An exit is payable only after the anchor that records it is verified.
  - *The fence* (standby): anchors carry their lineage and term signatures; the custodian
    checks the memo id, the link from the newest anchor it trusts, and the terms under
    `ZYN_FENCE_KEYS`, keeping every handoff it saw (`zynzapd::custody_fence`).
  - *Lapses* by txid, not nullifier: the custodian computes the txid it signs (ZIP-244 txids
    exclude signatures) and a trusted Zebra (`ZYN_CUSTODY_ZEBRA`) answering "unknown" 30 blocks
    past expiry marks the line lapsed. A view that cannot answer marks nothing.
  - *Treasury* (task 10) built as specified, on op 11 (`zynzapd::treasury_policy`).
  - *SOL and BTC*: no output-reading policy; their shares refuse mainnet without
    `ZYN_CUSTODY_UNSAFE_BLIND_SOL_BTC_MAINNET`, because no mainnet funds sit behind FROST SOL
    or BTC custodians (the mainnet SOL vault is a Squads multisig; BTC is signet).
