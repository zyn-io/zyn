# Custodian spend policy — design (CU-1)

Status: design only, not built. Audit finding CU-1 (31 Oct 2026); CU-2 (signed requests) is built
and is a prerequisite.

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

`OP_SPEND_ROUND1 = 9`, `OP_SPEND_ROUND2 = 10`, inside the CU-2 signed envelope.

Round one carries a **spend request**:

```text
version u8
network u8                      0 mainnet, 1 testnet
kind u8                         0 exit payout, 1 anchor
envelope                        consensus branch id u32, expiry height u32, pool u8 (Orchard | Ironwood)
transparent outputs             count u16, (value u64, script bytes)*
orchard bundle (PCZT fields)    flags, value_sum, anchor, actions*:
                                  cv_net, spend{nullifier, rk, alpha, recipient, value, rho, rseed,
                                  dummy_sk?, fvk?, witness?}, output{cmx, ephemeral_key, enc_ciphertext,
                                  out_ciphertext, recipient, value, rseed, ock?, user_address?}, rcv
```

These are exactly the fields of `orchard::pczt::Bundle` (orchard 0.15.5) the coordinator already
holds after `payout::build` and `finalize_io` (payout.rs:274, :610). The `pczt` crate is not in the
tree today; rather than add it for its container format, encode the orchard PCZT fields with the
same length-prefixed helpers as `custody_net.rs` and rebuild them on the custodian with
`orchard::pczt::{Bundle, Action, Spend, Output}::parse` (orchard src/pczt/parse.rs). If a later
`pczt` release matches our `zcash_primitives`, switch the encoding to `Pczt::serialize` without
changing the checks.

Proofs and the binding signature are not sent: the custodian does not need them to know what it
authorises, and the coordinator still adds them after aggregation.

Round two is unchanged in shape (one `SigningPackage` per signed action) but the custodian checks
each package's message against the sighash **it computed**, not one it was sent.

### Checks in round one, in order, all fail closed

1. **Parse** the request with the existing bounds (`MAX_ACTIONS`, `MAX_FRAME`).
2. **Rebuild the transaction** the way `Payout::sighash` does (payout.rs:574): extract effects from
   the parsed bundle, `TransactionData::from_parts` (v5, Orchard) or `from_parts_v6` (Ironwood), and
   compute the ZIP-244 sighash with `signature_hash(.., SignableInput::Shielded, ..)`. This is the
   only sighash the custodian will sign. Move the rebuild into a function both sides call, so they
   cannot drift.
3. **Find the actions it signs.** For each action, `Spend::verify_rk(Some(&vault_fvk))` (orchard
   src/pczt/verify.rs:140). The ones that verify are vault spends and get a nonce each, with the
   alpha read from the spend; every other spend must be a dummy: it carries `dummy_sk`, and
   `verify_nullifier(None)` plus `value == 0`.
4. **Open every note.** For each vault spend, `verify_nullifier(Some(&vault_fvk))` (:103) binds the
   stated note (recipient, value, rho, rseed) to the nullifier the chain will see. For every
   output, `verify_note_commitment` (:167) binds the stated recipient and value to the `cmx` the
   chain will see. `verify_cv_net` (:55) binds each action's value commitment to those values.
   An output the custodian cannot open is refused: there is no "unknown output".
5. **Classify outputs.** An output to one of the vault's own addresses (internal or external
   scope, any diversifier the vault uses: `fvk.scope_for_address`) is change. Every other shielded
   output and every transparent output is **outflow**.
6. **Fee.** `fee = Σ spends − Σ outputs − Σ transparent` must equal
   `zip317_fee(actions, transparent_outputs)` (payout.rs:264) exactly. A larger fee is refused.
7. **Kind.** `kind = anchor` must have zero outflow and exactly one memo-bearing output to the vault
   (the anchor memo, checked with the existing `memo` parser). `kind = exit` may have outflow.
8. **Caps** (below). Above a cap, refuse unless approved.
9. **Record** the outflow in the ledger (below), fsync, then commit nonces and reply.

Step 9 before the reply means a crash after recording counts the outflow even though nothing was
signed — the safe direction.

### How the custodian opens outputs: the FVK, not the OVK

Trial decryption with the vault OVK only works for outputs the builder encrypted to that OVK, and
the builder is the untrusted coordinator. The PCZT route does not depend on its cooperation: the
plaintext note fields travel with the request, and `verify_note_commitment` proves they are what
the commitment on chain commits to. The custodian needs the vault **FVK** (for `verify_rk`,
`verify_nullifier` and change detection): `ZYN_CUSTODY_VAULT_FVK=<file>` naming `viewing.hex`
(0600, CU-4), which every DKG'd share directory already holds. Note CU-5: for the mainnet vault the
FVK is `ak ‖ 0 ‖ 0`, so this adds no new secret to the custodian hosts.

## Caps and the approval path

Environment, per custodian, required when the spend ops are enabled:

```text
ZYN_CUSTODY_MAX_TX_ZAT    largest outflow one transaction may carry
ZYN_CUSTODY_MAX_DAY_ZAT   largest outflow in any rolling 24 h
```

Values are the user's decision. A starting point while the vault is small: per-transaction 5 ZEC,
per day 20 ZEC; raise with deposits. The node's exit batching must keep each payout under the
per-transaction cap (split the batch), or exits above it wait for approval.

**Approval.** A refusal over a cap logs one line per outflow (recipient, value) and an **approval
digest**: SHA-256 over `"zyn.custody.approve.v1" ‖ sorted vault nullifiers ‖ sorted (recipient,
value) outflows`. The digest ignores the per-build randomness (rseed, rcv, alpha), so it stays the
same when the coordinator retries the same payout. An operator who has checked the outflows runs

```text
zyn-custodian approve <digest> [--hours 24]
```

which writes `<share-dir>/approvals/<digest>` (0600) with an expiry. A matching request is allowed
past the caps once; the file is consumed when the request is recorded. Since the vault needs two
custodians, a large spend needs people at two hosts to approve it independently — the human path
is a quorum too.

## The outflow ledger

`<share-dir>/outflow.jsonl`, append-only, 0600, beside the share (the share directory is the one
place that already has to be private and backed up per host). One line per accepted round one:

```json
{"t":1761900000,"kind":"exit","nullifiers":["…"],"outflow":123456,"digest":"…","approved":false}
```

- **Rolling sum**: the sum of `outflow` over lines with `t > now − 86400`, **deduplicated by
  nullifier**: lines that share any nullifier spend the same notes, at most one of them can ever
  confirm, so they count once, as the largest. That keeps honest retries (new randomness, same
  notes) from eating the cap.
- Read in full at start and kept in memory; refuse to start (or to serve spend ops) if the file
  exists and cannot be read or parsed. A missing file is an empty ledger only on first start
  (`ZYN_CUSTODY_LEDGER_INIT=yes`); otherwise missing is refused, so deleting the file is not a way
  to reset the cap.
- Pruned of lines older than 7 days at start, by rewriting atomically (write + rename).

Each custodian keeps its own ledger and enforces its own caps. Two honest custodians agree because
they see the same requests; a coordinator that sends different requests to different custodians
gains nothing, since each enforces the cap against what it signed.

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
4. `spend_policy.rs`: checks 3-7 as pure functions over a parsed request and the vault FVK. Tests:
   `custodian_refuses_an_output_it_cannot_open`, `custodian_refuses_a_spend_of_a_note_that_is_not_the_vaults`,
   `custodian_refuses_a_dummy_with_value`, `custodian_refuses_a_fee_above_zip317`,
   `an_anchor_with_outflow_is_refused`, `change_to_the_vault_is_not_outflow`.
5. `outflow.rs`: the ledger (append, fsync, rolling sum with nullifier dedup, prune, refuse when
   missing). Tests: `a_retry_of_the_same_notes_counts_once`, `a_deleted_ledger_is_refused`,
   `the_rolling_window_forgets_after_24h`.
6. Caps and approvals: `approval_digest`, approval files with expiry, single use. Tests:
   `custodian_refuses_past_the_daily_cap_and_signs_with_an_approval_file`,
   `an_approval_is_used_once`, `an_expired_approval_is_ignored`.
7. `Participant::spend_round1/round2` with ops 9/10 in `custody_net.rs`; round two checks against
   the computed sighash. Test: the existing distributed round-trip, through the new ops; a round two
   with a different message is refused.
8. `Policy` trait and the observe/enforce/blind switches; `zyn-custodian` reads
   `ZYN_CUSTODY_VAULT_FVK`, `ZYN_CUSTODY_MAX_TX_ZAT`, `ZYN_CUSTODY_MAX_DAY_ZAT`,
   `ZYN_CUSTODY_POLICY`, `ZYN_CUSTODY_BLIND`, and gains `approve`. Test: observe mode signs and logs
   a would-refuse.
9. Coordinator: `sign_all_with` sends spend requests (anchor.rs, object_exit.rs); exit batching
   splits payouts above `ZYN_CUSTODY_MAX_TX_ZAT` (node knows the cap from its own env). Test: a batch
   over the cap becomes two payouts.
10. Treasury policy in `zynzapd` (intent decode, allowlist, item cap) and the treasury request
    carrying the intent; zyn-claim and zyn-team-vote send it. Tests:
    `treasury_custodian_refuses_an_op_outside_its_list`, `treasury_item_transfers_stop_at_the_daily_cap`.
11. RUNBOOK: env, approval procedure, rollout steps above, and the log lines to watch.
