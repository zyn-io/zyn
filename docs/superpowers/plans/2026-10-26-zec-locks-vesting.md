# Scheduled ZEC — Phase 1: locks and vesting from any Zcash wallet — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Anyone can lock ZEC until a date, or vest it to a beneficiary in steps, by paying one ZIP-321 request from any Zcash wallet. Releases arrive as shielded ZEC at the beneficiary's own address, and anyone with the link can see the lock's terms. Testnet 212.

**Architecture:**
- **Schedule extension.** The Zyn Pay schedule gains an optional extension: payout and refund as vault exit destinations, who may stop it, and whether its terms are public.
- **Pay-on-deposit.** A new operator op, `PayFund` (75), creates the schedule straight from a confirmed ZEC deposit. The deposit lands on a per-intake vault address, and the intake's terms are fixed by its id, so the payer never comes back to sign.
- **Payouts.** The pay clock pays these schedules as `PendingExit`s, which the existing exit settler pays to the revealed addresses. The node lodges those reveals when the intake is made.
- **Web.** A new static app, `apps/zyn-pay-web`, makes intakes, keeps a stoppable grant's key in a passkey, and shows the public lock page. ZynScan serves the same terms by id.

**Tech Stack:**
- Rust: objectvm, zyn-vm, zynzapd.
- Vanilla JS + Vite, importing Nap's core from `apps/nap-web/src`.
- Tests: `node --test` and Playwright e2e.

**Spec:** `docs/superpowers/specs/2026-10-26-zec-scheduled-transactions-design.md` ("Order of work" step 1). It builds on `docs/superpowers/specs/2026-10-23-zyn-scheduled-payments-design.md` (Pay ops 69–74, live on testnet 212).

**Not in this plan:** subscriptions and the merchant API (phase 2), Jade token locks (phase 3), mainnet (phase 4), and opening the hidden account with a Solana, EVM or Nap sign-in (optional in the spec; later).

## Global Constraints

- **Op `PayFund` = code 75, program `pay-fund`, operator only.** No other op is added. `PayCancel` (71) is reused as the vesting stop.
- **Replay safety.** A history with no `PayFund` reaches exactly the roots it reached before. A schedule without an extension encodes byte-for-byte as today. The extension is flagged by setting bit `0x80` on the schedule's state byte, followed by the extension bytes.
- **Fixed destinations.** No op changes a schedule's payout or refund destination after creation.
- **Asset.** Extended schedules hold a deposited (not derived) asset. The node's intake makes ZEC ones only.
- **Amounts.** Each release is at least `MIN_EXIT_PAY = 0.01 ZEC` (`Fixed(10_000_000_000_000_000)`) and a whole number of zatoshi (`amount.0 % 10_000_000_000 == 0`).
- **Fee.** 0.5% of each release (`PAY_FEE_BPS = 50`), rounded down to whole zatoshi, to the ZYN pot. There is no bridge fee on `PayFund`.
- **Small remainders.** Any amount owed back below `MIN_EXIT_REMAINDER = 0.001 ZEC` (`Fixed(1_000_000_000_000_000)`) goes to the ZYN pot instead of an exit, because the settler takes the network fee from the payout. The create page states this.
- **Public terms.** Every lock and vesting schedule is `public: true`, which means `zyn_paySchedules` and ZynScan show its terms by id. Neither ever returns a payer, a destination or an address.
- **Stop authority.** `Stop::Nobody` refuses every `PayCancel`. `Stop::Payer` lets the payer stop it, and the remainder goes to the refund destination. A public schedule refuses `PayTopUp`.
- **Passkeys** use relying party `pay.zyn-network.com` (the page's own host; `localhost`/`127.0.0.1` for a local build), changed after the audit from `zyn-network.com`; see DECISIONS §189.10. The passkey's `user.id` is the 32-byte account entropy.
- **Copy** follows `~/.claude/CLAUDE.md` and `docs/MESSAGING.md`:
  - **Page titles:** "Lock", "Vesting", "Lock details".
  - **Inline before payment:** "Zyn's threshold vault holds the ZEC until it is paid out.", "Zyn's operator sees who pays whom." and "0.5% of each release and the Zcash network fee come out of each payment."
  - **Never:** "auto-debit", or any slogan.
- **Privacy:** never put addresses or ids in query strings. The lock page id goes in the URL fragment (`view.html#<id>`).

## Review Focus

1. **The deposit arrives after the first release date** (a lock whose date passed while confirmations were pending). The schedule is created and pays at the next tick, rather than refunding or refusing. Test: `fund_after_first_due_pays_next_tick` (Task 4).
2. **Paying an odd amount** (1.2345 ZEC to a 0.5-per-release vesting with 2 releases). Two releases are set aside, and 0.2345 goes back to the refund address as one exit. Test: `fund_takes_whole_releases_and_returns_the_rest` (Task 4).
3. **Paying the same lock twice** (a second ZIP-321 payment to the same address). The second deposit goes back whole to the refund address, and the lock is unchanged. Test: `second_payment_to_a_public_schedule_is_returned` (Task 4).
4. **Restart mid-credit.** The same Zcash txid seen again is refused as already credited, and nothing is created twice. Test: `fund_is_credited_once_per_txid` (Task 4).
5. **A stolen key on an unstoppable lock.** `PayCancel` from any account, the zero account included, is refused. A stoppable grant's stop sends only to the refund destination. Tests: `nobody_can_stop_a_lock`, `stop_returns_to_the_refund_destination` (Task 3).

---

## File Structure

- `objectvm/src/pay.rs`: modify. `ScheduleExt`, `Stop`, `PayTerms`, `intake_id`, `check_terms`, `fee_of_exit`, the extension encoding, `apply_pay_fund`, and exit payouts in the clock, cancel and term end.
- `objectvm/src/lib.rs`: modify. `Op::PayFund`, the code-75 encode/decode, operator authority, dispatch.
- `zyn-vm/src/program.rs`: modify. `pay_fund()` and `is_named`.
- `objectvm/tests/pay_exit.rs`: create. Behaviour tests through `apply`.
- `zynzapd/src/object_ingress.rs`: modify. `plan(..., intakes)` routes intake credits to `PayFund`.
- `zynzapd/src/object_bridge.rs`: modify. `decide(..., intakes)` and `external_ref_of` for `PayFund`.
- `zynzapd/src/bin/zyn-object-node.rs`: modify. Intake registry, the `zyn_payIntake` RPC, JSON fields.
- `zynzapd/src/bin/zynscan.rs`: modify. `/api/lock/<id>` and the "Pay funded" label.
- `apps/zynscan/app.js`: modify. The `#/lock/<id>` view.
- `apps/zyn-pay-web/`: create.
  - Config and pages: `package.json`, `vite.config.js`, `index.html`, `lock.html`, `vesting.html`, `view.html`, `styles.css`.
  - Modules: `src/config.js`, `src/account.js`, `src/passkey.js`, `src/intake.js`, `src/terms.js`, `src/create.js`, `src/view.js`.
  - Unit tests: `tests/*.test.mjs`.
- `apps/nap-connect/tests/zec-lock.e2e.mjs`: create. The live e2e.
- `DECISIONS.md` (§189), `RUNBOOK.md`, `docs/MESSAGING.md`, and the spec's status line: modify.

---

### Task 1: Schedule extension, terms and intake id

**Files:**
- Modify: `objectvm/src/pay.rs`
- Test: unit tests in `objectvm/src/pay.rs`

**Interfaces:**
- Produces:
  - `pub enum Stop { Payer, Nobody }`
  - `pub struct ScheduleExt { pub payout: Hash, pub refund: Hash, pub stop: Stop, pub public: bool }` (Copy, Eq, Debug)
  - `Schedule` gains `pub ext: Option<ScheduleExt>`. Every existing constructor sets `None`.
  - `pub struct PayTerms { pub payer: AccountId, pub asset: Address, pub amount: Fixed, pub every: Every, pub first_due: u64, pub periods: Option<u32>, pub reference: Hash, pub nonce: Hash, pub ext: ScheduleExt }`
  - `pub fn encode_terms(e: &mut Encoder, t: &PayTerms)` and `pub fn decode_terms(d: &mut Decoder) -> Option<PayTerms>`
  - `pub fn intake_id(t: &PayTerms) -> Hash`: domain `objectvm.pay.intake.v1` over `encode_terms`.
  - `pub fn fee_of_exit(amount: Fixed) -> Fixed`: `fee_of`, rounded down to whole zatoshi.
  - `pub const MIN_EXIT_PAY: Fixed = Fixed(10_000_000_000_000_000)` and `pub const MIN_EXIT_REMAINDER: Fixed = Fixed(1_000_000_000_000_000)`
  - `impl ObjectVm { pub fn check_terms(&self, t: &PayTerms) -> Result<(), &'static str> }`

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn a_schedule_without_ext_encodes_as_before() {
    // PLAIN_LEAF_HEX: the leaf of plain() under today's schedule_bytes, printed once
    // with the unchanged code and pasted here before Step 3 touches the encoder.
    assert_eq!(hex(&schedule_leaf(&ID, &plain())), PLAIN_LEAF_HEX);
}
#[test]
fn ext_round_trips_through_encode_decode() { /* Pay with one ext schedule: decode(encode(p)) == p */ }
#[test]
fn intake_id_binds_every_term() {
    // changing any one field of PayTerms (payer, asset, amount, every, first_due, periods,
    // reference, nonce, ext.payout, ext.refund, ext.stop, ext.public) changes intake_id
}
#[test]
fn fee_of_exit_is_whole_zatoshi() {
    assert_eq!(fee_of_exit(Fixed(10_000_000_000_000_000)).0, 50_000_000_000_000);   // 0.01 ZEC → 5,000 zat
    assert_eq!(fee_of_exit(Fixed(10_000_000_000_000_000 + 30_000_000_000)).0 % 10_000_000_000, 0);
}
#[test]
fn check_terms_refuses() {
    // each case refused with its message:
    // amount < MIN_EXIT_PAY                         "a release below the minimum"
    // amount not whole zatoshi                      "a release must be whole zatoshi"
    // every Days(0)                                 "a schedule needs a period above nothing"
    // periods None or Some(0) with ext.public       "a lock or vesting grant needs a number of releases"
    // ext.payout or ext.refund zero                 "a destination is missing"
    // Stop::Payer with payer [0;32]                 "a stoppable grant needs a payer"
    // asset that is an item or derived              "only deposited coins can be scheduled to Zcash"
}
```

`PLAIN_LEAF_HEX` is captured by running the leaf encoder on the current code before Step 3. The test pins today's bytes.

- [ ] **Step 2: Run `cargo test -p objectvm pay::tests`.** Expected: FAIL to compile (`ScheduleExt` is undefined).

- [ ] **Step 3: Implement the types, `encode_terms`/`decode_terms`, `intake_id`, `fee_of_exit` and `check_terms`, and the extension encoding.**
  - In `schedule_bytes`, when `ext` is `Some`, write `state_byte | 0x80`, then `payout`, `refund`, `stop` (`0` = Payer, `1` = Nobody) and `public` (`u8`).
  - `decode` reads the state byte. If `0x80` is set, it reads the extension and masks the bit off.
  - `check_terms` does not check `first_due` against the clock. Money may arrive after the date (Review Focus 1).

- [ ] **Step 4: Run `cargo test -p objectvm`.** Expected: all pass, the existing `objectvm/tests/pay.rs` included.

- [ ] **Step 5: Commit** — `git add objectvm/src/pay.rs && git commit -m "Scheduled ZEC: schedule extension (exit payout/refund, stop, public), pay terms and intake id"`

---

### Task 2: `PayFund` on the wire

**Files:**
- Modify: `zyn-vm/src/program.rs`, `objectvm/src/lib.rs`
- Test: `objectvm/tests/pay_exit.rs` (create)

**Interfaces:**
- Consumes: `PayTerms`, `encode_terms`, `decode_terms` (Task 1)
- Produces:
  - `pub fn pay_fund() -> ProgramId` (`named(b"pay-fund")`), added to `is_named`
  - `Op::PayFund { program: ProgramId, terms: PayTerms, gross: Fixed, external_ref: Hash }`, code 75, operator only (in `intent_authorities` next to `PayClock`)
  - Dispatch calls `self.apply_pay_fund(&terms, gross, &external_ref)` (Task 4). Until Task 4, a stub refuses with `"not yet"`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn pay_fund_round_trips_on_the_wire() { /* encode_intent → decode_intent == op */ }
#[test] fn pay_fund_is_operator_only() { /* intent_authorities(&op).is_empty() — same as PayClock */ }
#[test] fn pay_fund_with_the_wrong_program_is_refused() { /* Receipt::Refused("wrong program for a pay fund") */ }
```

- [ ] **Step 2: Run `cargo test -p objectvm --test pay_exit`.** Expected: FAIL to compile.
- [ ] **Step 3: Add the program, the variant, encode/decode at code 75, the authority and the dispatch.** Follow `PayClock`: commit fefd384 shows each place an op is wired.
- [ ] **Step 4: Run `cargo test -p objectvm`.** Expected: PASS.
- [ ] **Step 5: Commit** — `git commit -m "Scheduled ZEC: PayFund (75) on the wire, operator only"` (pathspecs: the two source files and the test).

---

### Task 3: Exit payouts, stop and top-up rules

**Files:**
- Modify: `objectvm/src/pay.rs`
- Test: `objectvm/tests/pay_exit.rs`

**Interfaces:**
- Consumes: `Schedule.ext`, `fee_of_exit`, `MIN_EXIT_REMAINDER`
- Produces: `fn pay_exit(&mut self, asset: Address, amount: Fixed, destination: Hash)` (crate-private).
  - **Below `MIN_EXIT_REMAINDER`:** sends `amount` to the pot (`market.to_pol`).
  - **Otherwise:** pushes `PendingExit { asset, amount, destination, since_epoch: self.epoch, paid_by: None }` and lowers `issued[asset]` by `amount`.

Tests build a schedule with an extension by applying `PayFund` (Task 4). So write these tests with a helper `fund(vm, terms, gross, txid)` that applies the op, and mark them `#[ignore]` until Task 4 lands. Then un-ignore them in Task 4, Step 4.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn a_release_becomes_an_exit_to_the_payout() {
    // vesting 2 × 0.5 ZEC daily, funded 1.0; clock to first_due →
    // exits.last() == PendingExit{ amount: 0.5 − fee_of_exit(0.5), destination: payout }; pot 0.5; index 1;
    // issued fell by the net; ZYN pot rose by the fee; conserved() is Ok
}
#[test] fn the_last_release_ends_it_and_returns_nothing_when_nothing_is_left() { /* state Ended, no refund exit */ }
#[test] fn nobody_can_stop_a_lock() {
    // Stop::Nobody: PayCancel from the payer field (zero), from a random account → Refused("this schedule cannot be stopped")
}
#[test] fn stop_returns_to_the_refund_destination() {
    // Stop::Payer, payer P: PayCancel by P after one release → exit to ext.refund of the pot; state Cancelled;
    // PayCancel by Q → Refused("not your schedule")
}
#[test] fn a_public_schedule_cannot_be_topped_up() { /* PayTopUp → Refused("a lock or vesting grant cannot be topped up") */ }
#[test] fn a_dust_remainder_goes_to_the_pot() { /* pay_exit with 0.0009 ZEC → no new exit, pol +0.0009 */ }
```

- [ ] **Step 2: Run `cargo test -p objectvm --test pay_exit -- --include-ignored`.** Expected: FAIL.
- [ ] **Step 3: Implement.**
  - In `pay_one_period`: when `ext` is `Some`, the fee is `fee_of_exit` and the net goes to `pay_exit(asset, net, ext.payout)` instead of `Market::pay`. When the term ends, the remaining pot goes to `pay_exit(asset, rest, ext.refund)`.
  - In `apply_pay_cancel`: `Stop::Nobody` is refused. When `ext` is `Some`, the pot goes to `pay_exit(asset, pot, ext.refund)`.
  - In `apply_pay_top_up`: a public `ext` is refused.
  - In `apply_pay_clock`'s fee headroom: use `fee_of_exit` for extended schedules.
- [ ] **Step 4: Run `cargo test -p objectvm`.** Expected: the non-ignored tests PASS, and the ignored ones are left for Task 4.
- [ ] **Step 5: Commit** — `git commit -m "Scheduled ZEC: releases, stops and term ends pay vault exits to fixed destinations"`

---

### Task 4: `PayFund` — a deposit that creates the schedule

**Files:**
- Modify: `objectvm/src/pay.rs`
- Test: `objectvm/tests/pay_exit.rs`

**Interfaces:**
- Consumes: `check_terms`, `intake_id`, `pay_exit`
- Produces: `pub(crate) fn apply_pay_fund(&mut self, terms: &PayTerms, gross: Fixed, external_ref: &Hash) -> Result<Receipt, &'static str>`, returning `Receipt::Paid { id: intake_id(terms) }`.

Rules, in order:
1. **Refusals, with no write:** `gross <= 0`, `external_ref == [0;32]`, `ext.refund == [0;32]`, or `self.deposits` already contains `external_ref` ("that deposit is already credited").
2. **Credit:** insert into `self.deposits` and raise `issued[asset]` by `gross`.
3. **Return the whole gross** to `ext.refund` (`pay_exit`) when any of these hold:
   - `check_terms` fails;
   - the pay clock has not started;
   - a schedule with this id exists and is public, ended or cancelled.
4. **Existing, not public** (phase 2's subscriptions): top up with whole periods, capped by `remaining`. The rest goes to the refund.
5. **New:** `n = min(gross / amount, periods)`.
   - If `n == 0`, return the whole gross.
   - Otherwise create `Schedule { payer: terms.payer, payee: [0;32], index: 0, remaining: terms.periods, pot: n × amount, state: Active, ext: Some(terms.ext), .. }` under `intake_id(terms)`, and return `gross − pot`.

- [ ] **Step 1: Write the failing tests** (and un-ignore Task 3's)

```rust
#[test] fn fund_creates_a_lock_from_a_deposit() { /* 1 release of 1 ZEC, gross 1 ZEC → schedule active, pot 1 ZEC, issued +1, conserved */ }
#[test] fn fund_takes_whole_releases_and_returns_the_rest() { /* 2 × 0.5, gross 1.2345 → pot 1.0, exit 0.2345 to refund */ }
#[test] fn fund_after_first_due_pays_next_tick() { /* first_due < pay.time → created; next PayClock pays release 0 */ }
#[test] fn second_payment_to_a_public_schedule_is_returned() { /* second fund (new txid) → whole gross exits to refund, pot unchanged */ }
#[test] fn fund_is_credited_once_per_txid() { /* same txid twice → second Refused("that deposit is already credited"), state equal */ }
#[test] fn fund_below_one_release_is_returned() { /* gross 0.3 for 0.5 releases → no schedule, exit 0.3 */ }
#[test] fn fund_with_bad_terms_is_returned_not_lost() { /* amount 0.001 ZEC → no schedule, whole gross exits to refund */ }
#[test] fn fund_before_the_clock_started_is_returned() { /* pay.time == 0 → exit to refund */ }
```

- [ ] **Step 2: Run `cargo test -p objectvm --test pay_exit`.** Expected: FAIL.
- [ ] **Step 3: Implement `apply_pay_fund`** and replace Task 2's stub.
- [ ] **Step 4: Run `cargo test -p objectvm` (whole crate, ignored tests now enabled).** Expected: PASS.
- [ ] **Step 5: Run `cargo test -p zynzapd` and the testnet replay check from `RUNBOOK.md` (replay of chain 212 from genesis with the new build).** Expected: every sealed root matches.
- [ ] **Step 6: Commit** — `git commit -m "Scheduled ZEC: PayFund creates a lock or vesting grant from a confirmed deposit; whatever it cannot take returns to the refund address"`

---

### Task 5: The node — intakes, `zyn_payIntake`, credits routed to `PayFund`

**Files:**
- Modify: `zynzapd/src/object_ingress.rs`, `zynzapd/src/object_bridge.rs`, `zynzapd/src/bin/zyn-object-node.rs`
- Test: unit tests in `object_ingress.rs` and in the node's test module

**Interfaces:**
- Consumes: `PayTerms`, `intake_id`, `check_terms`, `Op::PayFund`
- Produces:
  - `pub fn plan(vm, seed, zec, actions, intakes: &BTreeMap<AccountId, PayTerms>) -> Vec<Planned>` and `pub fn decide(vm, seed, zec, actions, vault, intakes) -> Pass`. A `Credit` whose `account` is an intake id becomes `Planned::Submit(PayFund { program: pay_fund(), terms, gross: amount, external_ref })`. A txid already in `vm.deposits` becomes `AlreadyCredited`. Intakes are checked before the viewing-key lookup.
  - `external_ref_of` also reads `Op::PayFund`.
  - **RPC `zyn_payIntake`** (public, POST body fields as strings):
    - **Fields:** `amount` (zatoshi per release), `every` (`d:N` or `m:N`), `first_due` (unix seconds), `periods`, `stop` (`payer` or `nobody`), `payer` (64 hex, or empty when `stop` is `nobody`), `nonce` (64 hex), `payout_address`, `refund_address`.
    - **Node side:**
      1. Parse both addresses (`settle::parse_destination` on the node's network).
      2. Pick a random 32-byte salt for each, and take `ext.payout` and `ext.refund` as `settle::zcash_commitment`.
      3. Build terms with `asset = the bridge's ZEC id`, `public = true` and `reference = [0;32]`.
      4. Refuse when `check_terms` fails, when `first_due` is before `pay.time`, or when the pay clock has not started.
    - **On success:**
      1. Append the encoded terms (hex) to `chain-{chain}.pay-intakes`.
      2. Append both reveals to the exit reveals file and `NEW_REVEALS`, as `zyn_exitReveal` does, without the waiting-exit check.
      3. Call `remember_issued(&intake_id)`.
    - **Returns** `{ intake, address: deposit_address(intake_id), payout: hex(ext.payout) }`.
    - **Bound:** the intakes file holds at most 200,000 lines, with the same message as the deposit watch.
  - The intakes file is loaded at startup into a `PAY_INTAKES: OnceLock<Mutex<BTreeMap<AccountId, PayTerms>>>`, and each id is passed to `remember_issued`.
  - **`zyn_paySchedules` adds four fields:**
    - `"public"`: bool;
    - `"stop"`: `"payer"`, `"nobody"` or null;
    - `"released"`: a decimal string, `index × amount`;
    - `"exit"`: bool.
    - When `exit` is true it omits `payee`. It never shows destinations.

- [ ] **Step 1: Write the failing tests**

```rust
// object_ingress.rs
#[test] fn a_deposit_to_an_intake_address_funds_its_schedule() { /* Credit{account: intake_id} → Planned::Submit(PayFund{gross: amount, terms}) */ }
#[test] fn an_intake_needs_no_viewing_key() { /* intake account unregistered → Submit, not AwaitingViewingKey */ }
#[test] fn an_intake_credit_seen_again_is_already_credited() { /* vm.deposits has txid → AlreadyCredited */ }
// node
#[test] fn intake_refuses_bad_terms_and_returns_an_address() { /* below minimum → error text; good → address starts with "utest" and intake hex */ }
#[test] fn schedule_json_for_a_lock_hides_payer_payee_and_destinations() { /* no "payer", "payee", "payout", "refund" keys; has public, stop, released */ }
```

- [ ] **Step 2: Run `cargo test -p zynzapd`.** Expected: FAIL.
- [ ] **Step 3: Implement** the `plan`/`decide` parameter (pass `&BTreeMap::new()` where nothing has intakes), the registry, the RPC, the JSON fields, and the RPC name in the node's method list.
- [ ] **Step 4: Run `cargo test -p zynzapd`.** Expected: PASS.
- [ ] **Step 5: Commit** — `git commit -m "Scheduled ZEC node: zyn_payIntake makes a per-intake deposit address, lodges both reveals; its deposits fund the schedule"`

---

### Task 6: ZynScan — lock terms by id

**Files:**
- Modify: `zynzapd/src/bin/zynscan.rs`, `apps/zynscan/app.js`, `apps/zynscan/styles.css`
- Test: the route tests in `zynscan.rs`, and `apps/zynscan/tests` if that view has a test there

**Interfaces:**
- Produces: `GET /api/lock/<64 hex>`.
  - **Public schedule:** 200 with `{ id, asset, amount, every, first_due, periods, released, index, state, stop, exits: [{ index, amount, paid_by }] }`. `exits` lists the exits this schedule's releases made, found by matching `ext.payout` and `ext.refund` against `vm.exits`; it shows amounts and txids, never destinations.
  - **Unknown or non-public id:** 404.
- `describe(Op::PayFund)` gives the label `"Pay funded"` and no details.
- The frontend route `#/lock/<id>` renders the terms and links each paid exit's `zcash_txid` as the other `Exit paid` rows do.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn lock_route_shows_public_terms_and_never_destinations() { /* fund a lock in ix.vm, route /api/lock/<id> → 200, no "payout"/"refund"/"payer" keys */ }
#[test] fn lock_route_hides_non_public_schedules() { /* a PayCreate schedule id → 404 */ }
#[test] fn pay_fund_is_labelled_without_details() { /* describe → ("Pay funded", _, Null) */ }
```

- [ ] **Step 2: Run `cargo test -p zynzapd --bin zynscan`.** Expected: FAIL.
- [ ] **Step 3: Implement the route, the label and the `#/lock/<id>` view.**
- [ ] **Step 4: Run `cargo test -p zynzapd --bin zynscan` and `npm test` in `apps/zynscan`.** Expected: PASS.
- [ ] **Step 5: Commit** — `git commit -m "ZynScan: a lock's public terms and its paid releases by id"`

---

### Task 7: `apps/zyn-pay-web` — account, passkey, intake and terms modules

**Files:**
- Create:
  - `apps/zyn-pay-web/package.json`: scripts `dev`, `build`, `test` (`node --test tests/`); deps `vite` at nap-web's version.
  - `apps/zyn-pay-web/vite.config.js`: multi-page inputs `index`, `lock`, `vesting`, `view`; alias `@nap` → `../nap-web/src`.
  - `apps/zyn-pay-web/src/{config,account,passkey,intake,terms}.js`
  - `apps/zyn-pay-web/tests/{account,passkey,intake,terms}.test.mjs`

**Interfaces:**
- **`config.js`:** `export function networkConfig(name = 'testnet')`. Returns nap-web's `public/config.json` entry for that id (the `rpcUrl` is what pages call). Phase 1 pages use `testnet`.
- **`account.js`:**
  - `export function newEntropy(): Uint8Array(32)`
  - `export function wordsOf(entropy): string` (`entropyToMnemonic` with the English wordlist)
  - `export function identityOf(entropy)`: `deriveIdentity(wordsOf(entropy))` from `@nap/core.js`
  - `export function entropyOfWords(words): Uint8Array(32)`
- **`passkey.js`:** adapted from `apps/cave-den/web/passkey.js`.
  - `export const passkeys = () => boolean`
  - `export function rpId(hostname): string`: the hostname itself (`pay.zyn-network.com`, or a local build's host); stop keys are saved only on those hosts. Changed after the audit; see DECISIONS §189.10.
  - `export async function saveEntropy(entropy, label, creds = navigator.credentials)`: `rp: { id: rpId(location.hostname), name: 'Zyn' }`, `user: { id: entropy, name: label, displayName: label }`, `residentKey: 'required'`, `userVerification: 'required'`.
  - `export async function entropyFromPasskey(creds = navigator.credentials): Uint8Array(32)`: `get` with `rpId`, reading `response.userHandle`.
- **`terms.js`:** pure functions. `lockParams` and `vestingParams` return exactly `zyn_payIntake`'s fields (Task 5) as strings, with `amount` in zatoshi.
  - `export function lockParams({ amountZec, unlockAt, payout, refund }) -> object`: one release, `every 'd:1'`, `periods 1`, `stop 'nobody'`, `payer ''`.
  - `export function vestingParams({ totalZec, releases, step /* 'd:1'|'d:7'|'m:1' */, firstAt, stoppable, payer, payout, refund }) -> object`: per-release amount `= total / releases`, which must divide into whole zatoshi or it throws "Pick a total that splits evenly into releases".
  - `export function zatoshi(zecText): bigint` (strict decimal, at most 8 places)
  - `export function releaseRows(s, nowSecs) -> [[label, value]]` for the lock page: "Amount", "Releases", "Next release", "Released", "Can be stopped", "State".
  - Constant `export const MIN_RELEASE_ZAT = 1_000_000n`, the 0.01 ZEC minimum.
- **`intake.js`:**
  - `export async function makeIntake(config, params) -> { intake, address, payout }`: `zyn_payIntake` through `@nap/object.js` `rpcPost`. It adds a random 32-byte `nonce` (hex) when `params` has none.
  - `export function paymentUri(address, zatoshi)`: `paymentRequest` from `@nap/zip321.js`.

- [ ] **Step 1: Write the failing tests** (`node --test`)

```js
test('rpId is the pay host itself', ...)  // 'pay.zyn-network.com'→'pay.zyn-network.com', 'localhost'→'localhost' (DECISIONS §189.10)
test('words round-trip to the same entropy and the same account', ...)            // entropyOfWords(wordsOf(e)) == e; identityOf(e).account stable
test('saveEntropy puts the entropy in user.id with the right rp', ...)            // fake creds records the create options
test('entropyFromPasskey returns userHandle and refuses a wrong length', ...)
test('lockParams makes one release that nobody can stop', ...)
test('vestingParams splits evenly or says why not', ...)                            // 1 ZEC / 3 → throws the message
test('zatoshi refuses more than 8 decimals and negatives', ...)
test('releaseRows never mentions an address', ...)
test('paymentUri is zcash:<address>?amount=<zec>', ...)
```

- [ ] **Step 2: Run `npm test` in `apps/zyn-pay-web`.** Expected: FAIL.
- [ ] **Step 3: Implement the five modules.**
- [ ] **Step 4: Run `npm test`.** Expected: PASS.
- [ ] **Step 5: Commit** — `git commit -m "zyn-pay-web: hidden account, passkey store, intake and terms modules"`

---

### Task 8: Lock and Vesting create pages

**Files:**
- Create: `apps/zyn-pay-web/{index,lock,vesting}.html`, `apps/zyn-pay-web/src/create.js`, `apps/zyn-pay-web/styles.css`
- Test: `apps/zyn-pay-web/tests/create.test.mjs`, for the pure step logic

**Interfaces:**
- Consumes: Task 7's modules, and `qrcode` (nap-web's version) for the QR.
- Produces:
  - `export function steps(kind, { stoppable, passkeysAvailable }) -> string[]`:
    - `['details', 'pay']` for a lock or an unstoppable grant;
    - `['details', 'key', 'pay']` for a stoppable grant;
    - the `key` step becomes `'words'` when `passkeysAvailable` is false.
  - `export async function create(kind, form, { saveKey })`: builds params, calls `makeIntake`, and returns `{ uri, address, link: 'view.html#' + intake }`.

**Page behaviour:**
- **`index.html`:** two links, "Lock" and "Vesting".
- **Lock form:** amount (ZEC), unlock date, beneficiary shielded address, refund address (defaults to the beneficiary, editable).
- **Vesting form:** total (ZEC), number of releases, step (daily, weekly, monthly), first release date, beneficiary address, refund address, and a "Grantor can stop it" checkbox.
- **Before payment, shown inline:**
  - the three disclosure sentences (Global Constraints);
  - the minimum ("At least 0.01 ZEC per release");
  - the note that a remainder under 0.001 ZEC goes to Zyn's fee pot.
- **Key step (stoppable vesting only):**
  - **With passkeys:** one button, "Save the stop key", calls `saveEntropy`.
  - **Without passkeys:** the 24 words, and a checkbox "I saved these words" that must be ticked to continue.
  - Creation does not continue until the key is saved.
  - After a passkey is saved, a quiet "Show the words" button reveals the 24 words on request (the spec's backup). They are never shown otherwise.
- **Pay step:**
  - the QR and the `zcash:` link, and the address with Copy;
  - "Pay this from any Zcash wallet. You can close this page.";
  - the lock page link (`view.html#<id>`) with Copy.
- **Not used:** no local or session storage holds keys or ids.

- [ ] **Step 1: Write the failing tests**

```js
test('a lock needs no key step', () => assert.deepEqual(steps('lock', {}), ['details', 'pay']));
test('a stoppable grant saves a key before payment', () => assert.deepEqual(steps('vesting', { stoppable: true, passkeysAvailable: true }), ['details', 'key', 'pay']));
test('without passkeys the key step is the words', () => assert.deepEqual(steps('vesting', { stoppable: true, passkeysAvailable: false }), ['details', 'words', 'pay']));
test('create returns the zcash: uri and a fragment link', async () => { /* fake makeIntake → uri starts 'zcash:', link 'view.html#<64hex>' */ });
```

- [ ] **Step 2: Run `npm test`.** Expected: FAIL.
- [ ] **Step 3: Implement the pages and `create.js`.**
- [ ] **Step 4: Run `npm test` and `npm run build`.** Expected: PASS, and `dist/` has the four pages.
- [ ] **Step 5: Commit** — `git commit -m "zyn-pay-web: Lock and Vesting pages — details, stop key, one ZIP-321 payment"`

---

### Task 9: Lock details page

**Files:**
- Create: `apps/zyn-pay-web/view.html`, `apps/zyn-pay-web/src/view.js`
- Test: `apps/zyn-pay-web/tests/view.test.mjs`

**Interfaces:**
- Consumes: `releaseRows`, `entropyFromPasskey`, `entropyOfWords`, `identityOf`; `submitIntent` (`@nap/ledger.js`) and `payCancelIntent` (`@nap/market.js`)
- Produces:
  - `export async function loadLock(config, id) -> schedule | null`: `zyn_paySchedules` with `ids: id`. It returns null unless `public` is true.
  - `export function stateText(s, waitingForPayment) -> string`: "Waiting for payment", "Active", "Finished" or "Stopped".
  - `export async function stop(config, entropy, id)`: signs `payCancelIntent({ payer: identityOf(entropy).account, schedule: id })` and submits it.

**Page behaviour:**
- The id comes from `location.hash`.
- Unknown id: "Waiting for payment. This page updates when the payment confirms." The page polls every 30 s.
- Found: `releaseRows`, a ZynScan link (`<scan>/#/lock/<id>`) and the custody sentence.
- **"Stop vesting" button:** shown only when `stop === 'payer'` and the state is active or unfunded.
  - It asks for the passkey, falling back to "Use my words" with a textarea.
  - It confirms with "Unreleased ZEC goes to the refund address you gave. This cannot be undone.", then calls `stop`.

- [ ] **Step 1: Write the failing tests**

```js
test('loadLock hides non-public schedules', ...)           // fake rpc returns public:false → null
test('stateText covers waiting, active, ended, cancelled', ...)
test('stop signs PayCancel for the account from the entropy', ...)  // fake submitIntent records intent bytes: tag 71, payer = identityOf(e).account, schedule = id
```

- [ ] **Step 2: Run `npm test`.** Expected: FAIL.
- [ ] **Step 3: Implement the page and `view.js`.**
- [ ] **Step 4: Run `npm test` and `npm run build`.** Expected: PASS.
- [ ] **Step 5: Commit** — `git commit -m "zyn-pay-web: lock details by link, ZynScan link, Stop vesting with the passkey or words"`

---

### Task 10: Live end-to-end on testnet 212

**Preconditions (the user):**
- Tasks 1–6 deployed to testnet with `ops/zyn-pay-rollout.sh testnet`.
- A test wallet holding at least 0.3 shielded testnet ZEC (`PHRASE_FILE`).

**Files:**
- Create: `apps/nap-connect/tests/zec-lock.e2e.mjs`

**Flow (PASS/FAIL lines as in `pay.e2e.mjs`):**
1. Serve `apps/zyn-pay-web/dist` on localhost. Playwright adds a virtual authenticator (CDP `WebAuthn.addVirtualAuthenticator`, `hasResidentKey`, `hasUserVerification`, `isUserVerified`).
2. **Lock:** 0.1 ZEC, unlock 4 minutes after the intake. The beneficiary is the Zcash address of `BENEFICIARY_PHRASE` (`ZecWallet(...).address()` as in `web.e2e.mjs`), and the refund goes to the payer's own address.
3. **Vesting:** 2 × 0.05 ZEC daily, first release in 4 minutes, stoppable, with the same addresses. The key is saved to the virtual passkey.
4. Pay each `zcash:` URI through Nap Connect `zec_pay` (approve in Nap, `NAP_LOCAL`), as `web.e2e.mjs` asks for it.
5. Poll `zyn_paySchedules` until each is active (allow up to 20 minutes for confirmations). Check:
   - `public`, `stop` and `released` are `"0"`;
   - the JSON has no `payer` or `payee` key.
6. Wait for the first release, which sets `index` to 1. Check `/api/lock/<id>` on the testnet ZynScan: one exit, then `paid_by` set within 30 minutes.
7. Stop the vesting grant on `view.html` with the virtual passkey. Check that the state is `cancelled` and that ZynScan lists a second exit, the refund.
8. Check that a `PayCancel` on the lock, signed by a fresh account, is refused with "this schedule cannot be stopped".
9. Cleanup: nothing is left to return. The lock pays out at its date to the beneficiary.

- [ ] **Step 1: Write the e2e.**
- [ ] **Step 2: Run** `PHRASE_FILE=… BENEFICIARY_PHRASE=… NAP_LOCAL=apps/nap-web/dist node apps/nap-connect/tests/zec-lock.e2e.mjs`. Expected: "all passed".
- [ ] **Step 3: Commit** — `git commit -m "Scheduled ZEC: live e2e on testnet 212 — lock, vesting, release paid on Zcash, stop with a passkey"`

---

### Task 11: Record it

**Files:**
- Modify: `DECISIONS.md` (new `## §189 — Scheduled ZEC: locks and vesting from any Zcash wallet (26 Oct 2026)`), `RUNBOOK.md`, `docs/MESSAGING.md`, and the spec's status line

**Content:**
- **§189 rows:**
  - the user's direction (quote);
  - custodial with no cap;
  - public lock terms;
  - passkey bound to `pay.zyn-network.com` (DECISIONS §189.10);
  - `PayFund` (75), and why it needs no payer signature (terms fixed by the intake id, which names the deposit address);
  - destinations fixed;
  - the fee rounded to whole zatoshi;
  - the `MIN_EXIT_PAY` and `MIN_EXIT_REMAINDER` values and why;
  - intake reveals lodged without a waiting exit;
  - the e2e result.
- **RUNBOOK:** the `zyn_payIntake` RPC, the intakes file, the e2e command, and the deploy of `zyn-pay-web`.
- **MESSAGING:**
  - **Approved:** "Lock or vest ZEC from any Zcash wallet", "Releases arrive as shielded ZEC", "Zyn's threshold vault holds the ZEC until it is paid out".
  - **Not allowed:** "trustless", "non-custodial", "auto-debit".

- [ ] **Step 1: Write the entries.**
- [ ] **Step 2: Commit** — `git commit -m "DECISIONS §189, RUNBOOK and MESSAGING: scheduled ZEC phase 1"`

---

### Task 12: Testnet rollout and pages (the user runs both)

- [ ] **Step 1:** The user runs `ops/zyn-pay-rollout.sh testnet`. It puts the verifier first and leaves `ZYN_PAY=on` as it is. Expected: the replica verifies, ZynScan agrees, and the sequencer resumes.
- [ ] **Step 2:** Build `apps/zyn-pay-web`. The user deploys it to the Cloudflare Pages project `zyn-pay` and adds `pay.zyn-network.com` in the dashboard. Expected: `https://pay.zyn-network.com/lock.html` loads.
- [ ] **Step 3:** Run Task 10's e2e against the deployed site (`PAY_WEB=https://pay.zyn-network.com`).
