//! `zynscan` — the object ledger's epochs and transactions, readable by anyone.
//!
//! Every intent the sequencer accepts is journaled before it is applied, one
//! file per epoch. This replays those files through `ObjectVm` — the rules a
//! replica uses, nothing interpreted by hand — and serves what the public may
//! see of the result over a small read-only HTTP API:
//!
//! * **Epochs**: number, sealed state root, when it sealed, how many
//!   transactions, and whether a Zcash transaction carries it yet.
//! * **Transactions**: sequence, epoch, the kind of operation, accepted or
//!   refused, and how many notes it created and spent.
//! * **Market state**: the node's own public `zyn_market` and `zyn_status`.
//! * **Bridge deposits by their source**: a Solana signature finds the
//!   deposit it made (`/api/solana/<signature>`), through the ledger's own
//!   reference for it (`sol_bridge::tx_ref`); any chain's deposit by that
//!   reference (`/api/ref/<hex>`); a deposit names the claim that took it,
//!   and the claim the deposits it took — never the account.
//! * **Withdrawals and their payouts**: a withdrawal names the transaction
//!   that settled it, and the settlement the withdrawal and the payout on the
//!   other chain. Its holder finds it by its exit commitment
//!   (`/api/exit/<hex>`, `H(address ‖ salt)`: only the holder knows the salt).
//!
//! What it does not serve is the reason it exists at tier 2 (DECISIONS
//! §130.12, §133.4): "private from the public; we can see them". Accounts,
//! amounts, owners and destinations of holders' operations never leave this
//! process. Operator operations (fees, collections, curve terms, item mints'
//! collection and serial) are public by nature and are shown whole; for a
//! holder's operation the public learns that it happened, what kind it was,
//! and which public object it touched (a pool, a curve token) — nothing that
//! says who, or how much.
//!
//! ```text
//!   ZYN_CHAIN_ID        the chain                       (required)
//!   ZYN_SCAN_DATA       the node's data dir (journal/)  (required)
//!   ZYN_SCAN_NODE       the node's JSON-RPC             (http://127.0.0.1:8499)
//!   ZYN_SCAN_LISTEN     HTTP, read-only                 (127.0.0.1:8090)
//!   ZYN_SCAN_REFRESH    seconds between reads           (5)
//!   ZYN_SCAN_NETWORK    label shown on the page         (testnet)
//!   ZYN_MAX_IO          the chain's I/O limit           (16, as the node)
//! ```
//!
//! Nothing here can write: it reads journal files and a public RPC, holds no
//! key and has no submit path. The chain is read on a timer, not per request,
//! so attention on the page never becomes load on the sequencer.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use objectvm::{ObjectVm, Op, Receipt};
use serde_json::{json, Value};
use zyn_vm::spec::MicrochainVm;

fn env(k: &str, d: &str) -> String {
    std::env::var(k).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| d.to_string())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A bridged coin's name, for the ones Zyn's bridges carry.
fn coin_name(network: &[u8], origin: &[u8]) -> Option<&'static str> {
    let net = String::from_utf8_lossy(network);
    if origin.is_empty() {
        return if net.starts_with("solana") {
            Some("SOL.zy")
        } else if net.starts_with("eip155:") {
            Some("ETH.zy")
        } else if net.starts_with("bitcoin") {
            Some("BTC.zy")
        } else {
            None
        };
    }
    // Liquity BOLD: mainnet, and the Sepolia stand-in.
    match hex(origin).as_str() {
        "6440f144b7e50d6a8439336510312d2f54beb01d" | "d58c9e3eebe83fda55d59c186e86b37aa5d0f79a" => Some("BOLD.zy"),
        _ => None,
    }
}

/// 32 bytes written as 64 hex digits.
fn hash32(s: &str) -> Option<[u8; 32]> {
    let s = s.trim_start_matches("0x");
    if s.len() != 64 || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// A Solana signature: 64 bytes in base58 (88 characters at most).
fn is_solana_signature(s: &str) -> bool {
    (64..=88).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric() && !b"0OIl".contains(&c))
}

// ---------------------------------------------------------------------------
// What the public may see of one intent.

/// Holder lending is shown as "Lending" and nothing more: a refusal's reason
/// ("over its maximum") or the note counts (removing collateral spends none)
/// would say what was done.
fn redact(kind: &str, operator: bool, refusal: Option<String>, created: usize, spent: usize) -> (Option<String>, Option<usize>, Option<usize>) {
    if kind == "Lending" && !operator {
        (refusal.map(|_| "refused".to_string()), None, None)
    } else {
        (refusal, Some(created), Some(spent))
    }
}

struct Tx {
    seq: u64,
    epoch: u64,
    kind: &'static str,
    operator: bool,
    ok: bool,
    refusal: Option<String>,
    /// Notes created and spent; `None` where the counts would tell what
    /// kind of intent it was (holder lending).
    created: Option<usize>,
    spent: Option<usize>,
    detail: Value,
}

impl Tx {
    fn json(&self) -> Value {
        json!({
            "seq": self.seq, "epoch": self.epoch, "kind": self.kind, "operator": self.operator,
            "ok": self.ok, "refusal": self.refusal, "created": self.created, "spent": self.spent,
            "detail": self.detail,
        })
    }
}

/// The kind of an operation, whether only the operator may send it, and the
/// fields of it that are public. For a holder's operation that is at most a
/// public object id; never an account, an amount or a destination.
fn describe(op: &Op, receipts: &[Receipt]) -> (&'static str, bool, Value) {
    let from_receipt = |f: &dyn Fn(&Receipt) -> Option<Value>| receipts.iter().find_map(f).unwrap_or(Value::Null);
    match op {
        Op::Mint { .. } => ("Mint (devnet)", true, Value::Null),
        Op::Spend { .. } => ("Transfer", false, Value::Null),
        // Which chain's transaction paid it is filled in by `bridge_links`,
        // which knows the exit's coin; ZEC's is a Zcash txid.
        Op::SettleExit { index, txid, .. } => ("Exit paid", true, json!({ "index": index, "zcash_txid": hex(txid) })),
        Op::Register { .. } => ("Register", false, Value::Null),
        // Which coin leaves is filled in by `bridge_links`; never how much,
        // whose, or where to.
        Op::Withdraw { .. } => ("Withdrawal", false, Value::Null),
        Op::Deposit { .. } => ("Deposit", true, Value::Null),
        Op::DepositWithFee { .. } => ("Deposit", true, Value::Null),
        Op::PlaceOffer { .. } => ("Offer placed", false, Value::Null),
        Op::CancelOffer { .. } => ("Offer cancelled", false, Value::Null),
        Op::TakeOffer { .. } => ("Offer taken", false, Value::Null),
        Op::CreatePool { .. } => (
            "Pool created",
            false,
            from_receipt(&|r| match r {
                Receipt::Pooled { pool, .. } => Some(json!({ "pool": hex(pool) })),
                _ => None,
            }),
        ),
        Op::AddLiquidity { pool, .. } => ("Liquidity added", false, json!({ "pool": hex(pool) })),
        Op::RemoveLiquidity { pool, .. } => ("Liquidity removed", false, json!({ "pool": hex(pool) })),
        Op::Swap { pool, .. } => ("Swap", false, json!({ "pool": hex(pool) })),
        Op::Claim { .. } => ("Claim", false, Value::Null),
        Op::CreateLaunch { .. } => (
            "Launch created",
            false,
            from_receipt(&|r| match r {
                Receipt::Launched { token } => Some(json!({ "token": hex(token) })),
                _ => None,
            }),
        ),
        Op::Commit { .. } => ("Launch commit", false, Value::Null),
        Op::SetFees { bridge_bps, .. } => ("Fees set", true, json!({ "bridge_bps": bridge_bps })),
        Op::RegisterCollection { asset, creator, quote, fee_bps, cap, .. } => (
            "Collection registered",
            true,
            json!({ "collection": hex(asset), "creator": hex(creator), "quote": hex(quote), "fee_bps": fee_bps, "cap": cap }),
        ),
        Op::List { .. } => ("Item listed", false, Value::Null),
        Op::MintItem { collection, serial, .. } => ("Item minted", true, json!({ "collection": hex(collection), "serial": serial })),
        Op::Redeem { asset, .. } => ("Item redeemed", false, json!({ "collection_asset": hex(asset) })),
        Op::CreateCurve { .. } => (
            "Coin created",
            false,
            from_receipt(&|r| match r {
                Receipt::CurveCreated { token } => Some(json!({ "token": hex(token) })),
                _ => None,
            }),
        ),
        Op::CurveTrade { token, .. } => ("Curve trade", false, json!({ "token": hex(token) })),
        // A route's venues are public objects, as a swap's pool is; who and how much are not.
        Op::Route { hops, .. } => (
            "Route",
            false,
            json!({ "venues": hops.iter().map(|h| match h.venue() { objectvm::route::Venue::Pool(p) => json!({ "pool": hex(&p) }), objectvm::route::Venue::Curve(t) => json!({ "token": hex(&t) }) }).collect::<Vec<_>>() }),
        ),
        Op::SetCurveTerms { fee_bps, bond, .. } => ("Curve terms set", true, json!({ "fee_bps": fee_bps, "bond": bond.0.to_string() })),
        Op::GateSale { collection, base, .. } => ("Sale gated to its list", true, json!({ "collection": hex(collection), "base": base })),
        // The list's keys are blinded; how many were added is public.
        Op::AllowBuyers { collection, keys, .. } => ("Accounts added to a sale's list", true, json!({ "collection": hex(collection), "added": keys.len() })),
        // A collection's DAO (§172): its terms are public, a proposal is public
        // by nature (what it asks, and whom it would pay), and so are a vote's
        // proposal, side and weight. Which items or accounts act never is.
        Op::SetDao { collection, backers, voting_epochs, quorum_bps, .. } => ("DAO terms set", true, json!({ "collection": hex(collection), "backers": backers, "voting_epochs": voting_epochs, "quorum_bps": quorum_bps })),
        // The Zcash clock (§173) is public so anyone can check each height's
        // hash against Zcash: a forged one is the operator hurrying a vote.
        Op::DaoClock { height, hash, .. } => ("Zcash clock", true, json!({ "zcash_height": height, "zcash_hash": hex(hash) })),
        Op::SetDaoTerms { collection, backers, window_blocks, quorum_bps, .. } => ("DAO terms set", true, json!({ "collection": hex(collection), "backers": backers, "window_blocks": window_blocks, "quorum_bps": quorum_bps })),
        Op::MemberPass { collection, .. } => ("Member pass", false, json!({ "collection": hex(collection) })),
        Op::Propose { collection, text, pay, .. } => ("Proposal", false, json!({
            "collection": hex(collection), "text": hex(text),
            "pay": pay.map(|p| json!({ "asset": hex(&p.asset), "amount": p.amount.0.to_string(), "to": hex(&p.to) })),
        })),
        Op::Vote { collection, proposal, items, choice, .. } => ("Vote", false, json!({
            "collection": hex(collection), "proposal": proposal, "items": items.len(),
            "choice": match *choice { objectvm::dao::BACK => "back", objectvm::dao::YES => "yes", _ => "no" },
        })),
        // The Zyn track (§176): its rule and the team's vote are public — the
        // team answers for its vote; members' votes stay as above.
        Op::SetZynTrack { collection, team, rule, share_bps, .. } => ("Zyn track set", true, json!({
            "collection": hex(collection), "team": hex(team),
            "rule": if *rule == objectvm::dao::RULE_WEIGHTED { "weighted" } else { "veto" }, "share_bps": share_bps,
        })),
        Op::ProposeZyn { collection, text, .. } => ("Zyn proposal", false, json!({ "collection": hex(collection), "text": hex(text) })),
        Op::TeamVote { collection, team, proposal, choice, .. } => ("Team vote", true, json!({
            "collection": hex(collection), "team": hex(team), "proposal": proposal,
            "choice": if *choice == objectvm::dao::YES { "yes" } else { "no" },
        })),
        Op::SetCurveQuote { quote, graduation_mc, bond, .. } => ("Launch asset set", true, json!({ "quote": hex(quote), "graduation_mc": graduation_mc.0.to_string(), "bond": bond.0.to_string() })),
        Op::SetSale { collection, ticket_price, claim_price, open_price, treasury_bps, .. } => (
            "Sale opened",
            true,
            json!({ "collection": hex(collection), "ticket_price": ticket_price.0.to_string(), "claim_price": claim_price.0.to_string(), "open_price": open_price.0.to_string(), "treasury_bps": treasury_bps }),
        ),
        // A ticket's id is its buyer's to derive; the count and the sale are public.
        Op::BuyTickets { collection, count, .. } => ("Tickets bought", false, json!({ "collection": hex(collection), "tickets": count })),
        Op::CloseSale { collection, zcash_height, zcash_hash, .. } => (
            "Sale closed",
            true,
            json!({ "collection": hex(collection), "zcash_height": zcash_height, "zcash_block": hex(zcash_hash) }),
        ),
        Op::PostDraw { collection, root, .. } => ("Draw posted", true, json!({ "collection": hex(collection), "root": hex(root) })),
        // Minted items are public (collection and serial); who claimed them is not.
        Op::ClaimItems { collection, serials, .. } => ("Items claimed", false, json!({ "collection": hex(collection), "serials": serials })),
        Op::PostOpenMint { collection, root, count, .. } => ("Open mint posted", true, json!({ "collection": hex(collection), "root": hex(root), "items": count })),
        Op::SetOpenTerms { collection, listed_price, cap, unbacked_credit, .. } => ("Open-mint terms set", true, json!({ "collection": hex(collection), "listed_price": listed_price.0.to_string(), "cap": cap, "unbacked_credit": unbacked_credit })),
        Op::MintOpen { collection, serial, .. } => ("Open mint", false, json!({ "collection": hex(collection), "serial": serial })),
        Op::SetVoucherCap { collection, cap, .. } => ("Burn tickets capped", true, json!({ "collection": hex(collection), "cap": cap })),
        // A burn is public on its own chain already; which Zyn account it
        // belongs to is not shown (the commitment hides it).
        Op::PostVoucher { collection, burn, count, .. } => ("Burn posted", true, json!({ "collection": hex(collection), "burn": hex(burn), "tickets": count })),
        // Sale credit (§182): the team's funding is public (it is the team's),
        // a burn's credit is public as its burn is on its own chain; who takes
        // it up and spends it is not.
        Op::FundSaleCredit { collection, amount, .. } => ("Sale credit funded", true, json!({ "collection": hex(collection), "amount": amount.0.to_string() })),
        Op::PostCredit { collection, burn, amount, .. } => ("Burn credited", true, json!({ "collection": hex(collection), "burn": hex(burn), "amount": amount.0.to_string() })),
        Op::RedeemCredit { collection, .. } => ("Credit taken up", false, json!({ "collection": hex(collection) })),
        Op::ClaimVoucherItems { collection, serials, .. } => ("Items claimed", false, json!({ "collection": hex(collection), "serials": serials })),
        Op::RegisterBridged { network, origin, decimals, .. } => (
            "Bridged asset registered",
            true,
            json!({ "network": String::from_utf8_lossy(network), "origin": hex(origin), "decimals": decimals }),
        ),
        // Like a ZEC deposit: which asset arrived, not how much or for whom.
        // `source` is the ledger's hash of the transaction on the other chain,
        // which is public there; whoever holds that transaction can match it.
        Op::DepositCommitted { asset, external_ref, .. } => ("Bridge deposit", true, json!({ "asset": hex(asset), "source": hex(external_ref) })),
        Op::ClaimDeposit { asset, .. } => ("Bridge deposit claimed", false, json!({ "asset": hex(asset) })),
        // Lending: which pool or pair, as a swap shows its pool; never how
        // much, never whose. Listings and prices are the operator's, public.
        Op::LendList { asset, max_ltv_bps, liquidation_bps, penalty_bps, .. } => (
            "Lending pool listed",
            true,
            json!({ "asset": hex(asset), "max_ltv_bps": max_ltv_bps, "liquidation_bps": liquidation_bps, "penalty_bps": penalty_bps }),
        ),
        Op::LendPrices { at, prices, .. } => (
            "Lending prices",
            true,
            json!({ "at": at, "prices": prices.iter().map(|(a, p)| json!({ "asset": hex(a), "usd": p.0.to_string() })).collect::<Vec<_>>() }),
        ),
        Op::LendLimits { asset, collateral_cap, borrow_cap, min_borrow_usd, .. } => (
            "Lending limits set",
            true,
            json!({ "asset": hex(asset), "collateral_cap": collateral_cap.0.to_string(), "borrow_cap": borrow_cap.0.to_string(), "min_borrow_usd": min_borrow_usd.0.to_string() }),
        ),
        // A holder's lending shows only that it happened: not which pool,
        // not which pair, not how much, not whose.
        Op::LendSupply { .. }
        | Op::LendWithdraw { .. }
        | Op::LendOpen { .. }
        | Op::LendRepay { .. }
        | Op::LendAddCollateral { .. }
        | Op::LendRemoveCollateral { .. } => ("Lending", false, Value::Null),
        // A lot is public (it has to be, to be bid on); its owner is not.
        Op::LendBid { lot, .. } => ("Auction bid", false, json!({ "lot": hex(lot) })),
        Op::LendRules { version, .. } => ("Lending rules", true, json!({ "version": version })),
        Op::LendTime { at, .. } => ("Lending clock", true, json!({ "at": at })),
        // Insurance is public (rounded) and protocol-owned; who added to it,
        // and how much, is not shown.
        Op::LendInsure { asset, .. } => ("Insurance added", false, json!({ "asset": hex(asset) })),
        // Offline payments. A witness and a bond are public; who locked,
        // paid or was paid is not.
        Op::WitnessBond { keys, threshold, asset, until_epoch, .. } => (
            "Witness bonded",
            false,
            json!({ "witness": hex(&objectvm::witness::set_id(keys, *threshold)), "asset": hex(asset), "until_epoch": until_epoch }),
        ),
        Op::ReleaseBond { witness, .. } => ("Witness bond released", false, json!({ "witness": hex(witness) })),
        Op::Lock { witness, notes, .. } => ("Locked to a witness", false, json!({ "witness": hex(witness), "notes": notes.len() })),
        Op::Unlock { notes, .. } => ("Unlocked", false, json!({ "notes": notes.len() })),
        Op::WitnessedSpend { body, .. } => ("Offline payment", false, json!({ "witness": hex(&body.witness) })),
        Op::ClaimEquivocation { body, .. } => ("Witness bond claim", false, json!({ "witness": hex(&body.witness) })),
        Op::CloseBond { witness, .. } => ("Witness bond burned", false, json!({ "witness": hex(witness) })),
        // A program is public like a pool: its address and code, never who
        // deployed or called it, or what they attached.
        Op::SetProgramTerms { byte_price, cycle_price, max_cycles, .. } => (
            "Program terms set",
            true,
            json!({ "byte_price": byte_price.0.to_string(), "cycle_price": cycle_price.0.to_string(), "max_cycles": max_cycles }),
        ),
        Op::Deploy { code_hash, .. } => ("Program deployed", false, from_receipt(&|r| match r {
            Receipt::Deployed { program, .. } => Some(json!({ "program": hex(program), "code": hex(code_hash) })),
            _ => None,
        })),
        Op::Call { target, .. } => ("Program call", false, json!({ "program": hex(target) })),
        Op::FundProgram { target, bytes, .. } => ("Program funded", false, json!({ "program": hex(target), "bytes": bytes })),
        Op::Upgrade { target, code_hash, new_admin, .. } => ("Program changed", false, json!({ "program": hex(target), "code": hex(code_hash), "immutable": new_admin.is_none() })),
        Op::UploadCode { code, .. } => ("Code uploaded", false, json!({ "code": hex(&objectvm::programs::code_hash(code)) })),
        // Zyn Pay, like a transfer: only that it happened. Never the payer,
        // the payee, the asset, the amount or the schedule or payment id.
        Op::PayCreate { .. } => ("Scheduled payment", false, Value::Null),
        Op::PayTopUp { .. } => ("Top-up", false, Value::Null),
        Op::PayCancel { .. } => ("Schedule cancelled", false, Value::Null),
        Op::PayOnce { .. } => ("Payment", false, Value::Null),
        Op::PayRefund { .. } => ("Refund", false, Value::Null),
        // The operator's clock, public like the lending clock.
        Op::PayClock { at, .. } => ("Pay clock", true, json!({ "at": at })),
        Op::PayFund { .. } => ("Pay funded", true, Value::Null),
        Op::Seal => ("Seal", true, Value::Null),
    }
}

// ---------------------------------------------------------------------------
// The index: replayed incrementally from the journal.

struct Epoch {
    n: u64,
    root: Option<[u8; 32]>,
    sealed_at: Option<u64>,
    seqs: Vec<u64>,
}

struct Index {
    chain: u32,
    max_io: u32,
    data: PathBuf,
    vm: ObjectVm,
    epochs: BTreeMap<u64, Epoch>,
    txs: BTreeMap<u64, Tx>,
    /// The next epoch file to read, and how many of its records are in.
    next_epoch: u64,
    applied_in_open: usize,
    anchors: BTreeMap<u64, (u64, String)>,
    /// Accepted bridge deposits by their source reference.
    refs: BTreeMap<[u8; 32], u64>,
    /// Deposits not yet claimed, by where they wait; and which claim took
    /// each deposit that was.
    waiting: BTreeMap<[u8; 32], Vec<u64>>,
    claimed_in: BTreeMap<u64, u64>,
    /// Bridged coins' names, by asset.
    coins: BTreeMap<[u8; 32], &'static str>,
    /// The transaction that made each exit (by its index in `vm.exits`),
    /// and the one that settled it.
    exit_tx: Vec<u64>,
    exit_paid_in: BTreeMap<u32, u64>,
    market: Value,
    status: Value,
    error: Option<String>,
    at: u64,
}

impl Index {
    fn new(chain: u32, max_io: u32, data: PathBuf) -> Index {
        Index {
            chain,
            max_io,
            data,
            vm: zynzapd::object_verify::fresh(chain, max_io),
            epochs: BTreeMap::new(),
            txs: BTreeMap::new(),
            next_epoch: 0,
            applied_in_open: 0,
            anchors: BTreeMap::new(),
            refs: BTreeMap::new(),
            waiting: BTreeMap::new(),
            claimed_in: BTreeMap::new(),
            coins: BTreeMap::new(),
            exit_tx: Vec::new(),
            exit_paid_in: BTreeMap::new(),
            market: Value::Null,
            status: Value::Null,
            error: None,
            at: 0,
        }
    }

    /// Read whatever the journal holds past where this index is. Stops at the
    /// open epoch; picks up its new records next time.
    fn ingest(&mut self) -> Result<(), String> {
        loop {
            let path = zyn::journal::epoch_path(&self.data, self.chain, self.next_epoch);
            let Ok(bytes) = std::fs::read(&path) else { return Ok(()) };
            let file = zyn::journal::read_epoch(&bytes).map_err(|e| format!("epoch {}: {e:?}", self.next_epoch))?;
            if file.version != 2 {
                return Err(format!("epoch {} is a version {} journal; zynscan reads version 2", file.epoch, file.version));
            }
            if file.chain_id != self.chain || file.epoch != self.next_epoch {
                return Err(format!("{} is not chain {} epoch {}", path.display(), self.chain, self.next_epoch));
            }
            let epoch_n = self.next_epoch;
            self.epochs.entry(epoch_n).or_insert(Epoch { n: epoch_n, root: None, sealed_at: None, seqs: Vec::new() });
            let mut sealed = false;
            for (seq, record) in file.records.iter().skip(self.applied_in_open) {
                let expected = self.vm.seq() + 1;
                if *seq != expected {
                    return Err(format!("sequence gap in epoch {epoch_n}: expected {expected}, got {seq}"));
                }
                let authorized = zyn_vm::verify::decode_authorized::<ObjectVm>(record, &self.vm)
                    .map_err(|e| format!("seq {seq} does not verify: {e:?}"))?;
                let op = authorized.into_intent();
                let exits_before = self.vm.exits.len();
                let receipts = self.vm.apply_committed(*seq, &op, record);
                for _ in exits_before..self.vm.exits.len() {
                    self.exit_tx.push(*seq);
                }
                let (kind, operator, mut detail) = describe(&op, &receipts);
                let refusal = receipts.iter().find_map(|r| match r {
                    Receipt::Refused(why) => Some(why.to_string()),
                    _ => None,
                });
                if refusal.is_none() {
                    self.bridge_links(&op, &receipts, *seq, &mut detail);
                }
                let (refusal, created, spent) = redact(kind, operator, refusal, op.created().len(), op.retired().len());
                self.txs.insert(*seq, Tx {
                    seq: *seq,
                    epoch: epoch_n,
                    kind,
                    operator,
                    ok: refusal.is_none(),
                    refusal,
                    created,
                    spent,
                    detail,
                });
                self.applied_in_open += 1;
                let e = self.epochs.get_mut(&epoch_n).expect("inserted above");
                e.seqs.push(*seq);
                if let Some(cp) = ObjectVm::sealed(&receipts) {
                    e.root = Some(cp.state_root);
                    e.sealed_at = std::fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs());
                    sealed = true;
                }
            }
            if !sealed {
                return Ok(());
            }
            self.next_epoch += 1;
            self.applied_in_open = 0;
        }
    }

    /// Take in what the node said (read with no lock held).
    fn absorb(&mut self, view: NodeView, mut errors: Vec<String>) {
        match view.status {
            Ok(v) => self.status = v,
            Err(e) => errors.push(format!("status: {e}")),
        }
        match view.market {
            Ok(v) => self.market = v,
            Err(e) => errors.push(format!("market: {e}")),
        }
        for r in view.anchors {
            if let (Some(e), Some(h), Some(t)) = (r["epoch"].as_u64(), r["height"].as_u64(), r["txid"].as_str()) {
                if h > 0 {
                    self.anchors.insert(e, (h, t.to_string()));
                }
            }
        }
        self.error = if errors.is_empty() { None } else { Some(errors.join("; ")) };
        self.at = now();
    }
}

/// The node's public reads, as one refresh takes them.
struct NodeView {
    status: Result<Value, String>,
    market: Result<Value, String>,
    anchors: Vec<Value>,
}

fn read_node(node: &str) -> NodeView {
    NodeView {
        status: zynzapd::object_client::call(node, "zyn_status", json!({})),
        market: zynzapd::object_client::call(node, "zyn_market", json!({})),
        anchors: match zynzapd::object_client::call(node, "zyn_anchors", json!({})) {
            Ok(Value::Array(rows)) => rows,
            _ => Vec::new(),
        },
    }
}

/// One refresh of the shared index. The lock is held only to take in new
/// journal records and the node's answers, never across a call to the node
/// (each may take up to its 30 s timeout) or a rebuild from genesis: every
/// API request waits on this lock, so holding it there stopped the page for
/// as long as the node was slow (audit AUX, Low tail).
fn refresh_shared(ix: &Mutex<Index>, node: &str) {
    let view = read_node(node);
    let mut errors = Vec::new();
    let failed = ix.lock().unwrap().ingest().err();
    if let Some(e) = failed {
        // A journal that no longer replays from where we were (a rewound
        // node, a restored backup) is rebuilt from genesis rather than
        // patched: the index must be what the files say, all of it. Built
        // aside and swapped in, so the page keeps answering meanwhile.
        let (chain, max_io, data) = {
            let i = ix.lock().unwrap();
            (i.chain, i.max_io, i.data.clone())
        };
        let mut fresh = Index::new(chain, max_io, data);
        let rebuilt = fresh.ingest();
        let mut i = ix.lock().unwrap();
        fresh.anchors = std::mem::take(&mut i.anchors);
        match rebuilt {
            Ok(()) => eprintln!("zynscan: rebuilt from genesis after: {e}"),
            Err(e2) => errors.push(format!("journal: {e2}")),
        }
        *i = fresh;
    }
    ix.lock().unwrap().absorb(view, errors);
}

impl Index {
    /// What ties a bridge deposit to its source and to the claim that took it.
    fn bridge_links(&mut self, op: &Op, receipts: &[Receipt], seq: u64, detail: &mut Value) {
        match op {
            Op::RegisterBridged { network, origin, .. } => {
                if let Some(name) = coin_name(network, origin) {
                    self.coins.insert(objectvm::bridge::asset_of(network, origin), name);
                }
            }
            Op::DepositCommitted { asset, external_ref, .. } => {
                self.refs.insert(*external_ref, seq);
                for r in receipts {
                    if let Receipt::DepositWaiting { key, .. } = r {
                        self.waiting.entry(*key).or_default().push(seq);
                    }
                }
                if let Some(name) = self.coins.get(asset) {
                    detail["coin"] = json!(name);
                }
            }
            Op::Withdraw { asset, .. } => {
                if let Some(name) = self.coins.get(asset) {
                    detail["coin"] = json!(name);
                }
            }
            Op::SettleExit { index, txid, .. } => {
                self.exit_paid_in.insert(*index, seq);
                detail["withdrawn_in"] = json!(self.exit_tx.get(*index as usize));
                // A bridged coin's payout is that chain's transaction (an
                // Ethereum hash as it is; Solana's and Bitcoin's as the
                // ledger's hash of it), not a Zcash one.
                if let Some(name) = self.vm.exits.get(*index as usize).and_then(|e| self.coins.get(&e.asset)) {
                    *detail = json!({ "index": index, "coin": name, "payout": hex(txid), "withdrawn_in": self.exit_tx.get(*index as usize) });
                }
            }
            Op::ClaimDeposit { owner, secret, asset, .. } => {
                let key = objectvm::bridge::deposit_key(&objectvm::bridge::deposit_commitment(owner, secret), asset);
                for d in self.waiting.remove(&key).unwrap_or_default() {
                    self.claimed_in.insert(d, seq);
                }
                if let Some(name) = self.coins.get(asset) {
                    detail["coin"] = json!(name);
                }
            }
            _ => {}
        }
    }

    /// A transaction as its own page shows it: with the anchor that carries
    /// it, and for the bridge, the claim or deposits on the other end.
    fn tx_json(&self, t: &Tx) -> Value {
        let mut v = t.json();
        v["anchor"] = self.anchor_for(t.epoch);
        match t.kind {
            "Bridge deposit" => v["claimed_in"] = json!(self.claimed_in.get(&t.seq)),
            "Bridge deposit claimed" => {
                v["deposits"] = json!(self.claimed_in.iter().filter(|(_, c)| **c == t.seq).map(|(d, _)| *d).collect::<Vec<_>>())
            }
            // The settlement of the exit this withdrawal made, once there is one.
            "Withdrawal" if t.ok => {
                let index = self.exit_tx.iter().position(|s| *s == t.seq);
                v["paid_in"] = json!(index.and_then(|i| self.exit_paid_in.get(&(i as u32))));
            }
            _ => {}
        }
        v
    }

    /// The first anchor at or after `epoch`: an anchor covers every epoch
    /// since the one before it.
    fn anchor_for(&self, epoch: u64) -> Value {
        match self.anchors.range(epoch..).next() {
            Some((e, (h, t))) => json!({ "epoch": e, "zcash_height": h, "zcash_txid": t }),
            None => Value::Null,
        }
    }

    fn epoch_json(&self, e: &Epoch, with_txs: bool) -> Value {
        let txs: Vec<&Tx> = e.seqs.iter().filter_map(|s| self.txs.get(s)).filter(|t| t.kind != "Seal").collect();
        let mut v = json!({
            "epoch": e.n,
            "sealed": e.root.is_some(),
            "root": e.root.map(|r| hex(&r)),
            "sealed_at": e.sealed_at,
            "txs": txs.len(),
            "refused": txs.iter().filter(|t| !t.ok).count(),
            "anchor": self.anchor_for(e.n),
        });
        if with_txs {
            v["transactions"] = Value::Array(txs.iter().map(|t| t.json()).collect());
        }
        v
    }
}

// ---------------------------------------------------------------------------
// HTTP.

fn query(path: &str) -> (String, BTreeMap<String, String>) {
    let (p, q) = path.split_once('?').unwrap_or((path, ""));
    let params = q
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    (p.trim_end_matches('/').to_string(), params)
}

use objectvm::pay::{Every, ScheduleState, Stop};

fn route(ix: &Index, network: &str, path: &str) -> (u16, Value) {
    let (p, q) = query(path);
    let num = |k: &str| q.get(k).and_then(|v| v.parse::<u64>().ok());
    let limit = num("limit").unwrap_or(25).clamp(1, 100) as usize;
    let user_txs = || ix.txs.values().filter(|t| t.kind != "Seal");
    match p.as_str() {
        "/api/summary" | "/api" => {
            let last_sealed = ix.epochs.values().rev().find(|e| e.root.is_some());
            (200, json!({
                "chain": ix.chain,
                "network": network,
                "epoch": ix.status.get("epoch").cloned().unwrap_or(Value::Null),
                "seq": ix.vm.seq(),
                "sealed_epochs": ix.epochs.values().filter(|e| e.root.is_some()).count(),
                "transactions": user_txs().count(),
                "refused": user_txs().filter(|t| !t.ok).count(),
                "last_root": last_sealed.and_then(|e| e.root).map(|r| hex(&r)),
                "last_sealed_epoch": last_sealed.map(|e| e.n),
                "last_sealed_at": last_sealed.and_then(|e| e.sealed_at),
                "anchored_through": ix.anchors.keys().next_back(),
                // The index's own replay against the node's word for it: equal
                // roots at the same sequence mean the journal this page reads
                // reproduces exactly the state the sequencer holds.
                "replayed_root": hex(&ix.vm.state_root()),
                "node_root": ix.status.get("state_root").cloned().unwrap_or(Value::Null),
                "agrees": match (ix.status.get("seq").and_then(Value::as_u64), ix.status.get("state_root").and_then(Value::as_str)) {
                    (Some(seq), Some(root)) if seq == ix.vm.seq() => Value::Bool(root == hex(&ix.vm.state_root())),
                    _ => Value::Null,
                },
                "kinds": user_txs().fold(BTreeMap::<&str, u64>::new(), |mut m, t| { *m.entry(t.kind).or_default() += 1; m }),
                "updated_at": ix.at,
                "error": ix.error,
                "privacy": "tier 2: accounts, amounts and owners of holders' operations are not published",
            }))
        }
        "/api/epochs" => {
            let before = num("before").unwrap_or(u64::MAX);
            let rows: Vec<Value> = ix.epochs.range(..before).rev().take(limit).map(|(_, e)| ix.epoch_json(e, false)).collect();
            (200, Value::Array(rows))
        }
        "/api/txs" => {
            let before = num("before").unwrap_or(u64::MAX);
            let rows: Vec<Value> = ix.txs.range(..before).rev().filter(|(_, t)| t.kind != "Seal").take(limit).map(|(_, t)| t.json()).collect();
            (200, Value::Array(rows))
        }
        "/api/market" => (200, json!({ "market": ix.market, "status": ix.status })),
        "/health" => (200, json!({ "ok": ix.error.is_none(), "updated_at": ix.at })),
        _ => {
            if let Some(n) = p.strip_prefix("/api/epoch/").and_then(|s| s.parse::<u64>().ok()) {
                return match ix.epochs.get(&n) {
                    Some(e) => (200, ix.epoch_json(e, true)),
                    None => (404, json!({ "error": "no such epoch yet" })),
                };
            }
            if let Some(n) = p.strip_prefix("/api/tx/").and_then(|s| s.parse::<u64>().ok()) {
                return match ix.txs.get(&n) {
                    Some(t) => (200, ix.tx_json(t)),
                    None => (404, json!({ "error": "no such transaction yet" })),
                };
            }
            if let Some(sig) = p.strip_prefix("/api/solana/") {
                if !is_solana_signature(sig) {
                    return (400, json!({ "error": "that is not a Solana transaction signature" }));
                }
                let r = zynzapd::sol_bridge::tx_ref(sig);
                return match ix.refs.get(&r) {
                    Some(seq) => (200, json!({ "seq": seq, "source": hex(&r) })),
                    None => (404, json!({ "error": "no bridge deposit on this ledger comes from that transaction", "source": hex(&r) })),
                };
            }
            if let Some(h) = p.strip_prefix("/api/ref/") {
                let Some(r) = hash32(h) else { return (400, json!({ "error": "a reference is 32 bytes of hex" })) };
                return match ix.refs.get(&r) {
                    Some(seq) => (200, json!({ "seq": seq, "source": hex(&r) })),
                    None => (404, json!({ "error": "no bridge deposit on this ledger has that reference yet" })),
                };
            }
            // The settlement a payout made: by the payout's hash as the ledger
            // keeps it (an Ethereum transaction hash as it is; a Solana or
            // Bitcoin transaction as its reference, which its holder computes).
            if let Some(h) = p.strip_prefix("/api/payout/") {
                let Some(t) = hash32(h) else { return (400, json!({ "error": "a payout is 32 bytes of hex" })) };
                let Some(i) = ix.vm.exits.iter().position(|e| e.paid_by == Some(t)) else {
                    return (404, json!({ "error": "no settlement on this ledger names that payout yet" }));
                };
                return (200, json!({ "index": i, "withdrawn_in": ix.exit_tx.get(i), "paid_in": ix.exit_paid_in.get(&(i as u32)) }));
            }
            // A withdrawal by its exit commitment, which only its holder can
            // compute: the transaction that made it and the one that paid it.
            if let Some(h) = p.strip_prefix("/api/exit/") {
                let Some(d) = hash32(h) else { return (400, json!({ "error": "an exit commitment is 32 bytes of hex" })) };
                let Some((i, e)) = ix.vm.exits.iter().enumerate().find(|(_, e)| e.destination == d) else {
                    return (404, json!({ "error": "no withdrawal on this ledger has that commitment yet" }));
                };
                let withdrawn_in = ix.exit_tx.get(i);
                return (200, json!({
                    "index": i,
                    "coin": ix.coins.get(&e.asset),
                    "withdrawn_in": withdrawn_in,
                    "epoch": withdrawn_in.and_then(|s| ix.txs.get(s)).map(|t| t.epoch),
                    "paid_in": ix.exit_paid_in.get(&(i as u32)),
                    "payout": e.paid_by.map(|t| hex(&t)),
                }));
            }
            // A lock or vesting grant by its id, when it is public: its terms
            // and the releases it made, found by where they were paid. The
            // destinations themselves are only compared, never shown.
            if let Some(h) = p.strip_prefix("/api/lock/") {
                let Some(id) = hash32(h) else { return (400, json!({ "error": "a lock is 32 bytes of hex" })) };
                let Some((s, x)) = ix.vm.market.pay.schedules.get(&id).and_then(|s| s.ext.filter(|x| x.public).map(|x| (s, x))) else {
                    return (404, json!({ "error": "no public lock on this ledger has that id" }));
                };
                // Comparing commitments is exact. Each is
                // `zcash_commitment(address, salt)` and the node draws a fresh
                // random salt for every destination, so a lock's payout and
                // its refund differ even for one address, and no other lock or
                // ordinary withdrawal shares either. A commitment is never the
                // address, so serving `kind` and `paid_by` shows no address.
                // The asset must match too, as defence in depth.
                let exits: Vec<Value> = ix.vm.exits.iter().enumerate()
                    .filter(|(_, e)| e.asset == s.asset && (e.destination == x.payout || e.destination == x.refund))
                    .map(|(i, e)| json!({
                        "index": i,
                        "amount": e.amount.0.to_string(),
                        "kind": if e.destination == x.payout { "release" } else { "refund" },
                        "paid_by": e.paid_by.map(|t| hex(&t)),
                    }))
                    .collect();
                return (200, json!({
                    "id": hex(&id),
                    "asset": hex(&s.asset),
                    "amount": s.amount.0.to_string(),
                    "every": match s.every { Every::Days(n) => json!({ "days": n }), Every::Months(n) => json!({ "months": n }) },
                    "first_due": s.first_due,
                    "periods": s.remaining,
                    "released": (i128::from(s.index) * s.amount.0).to_string(),
                    "index": s.index,
                    "state": match s.state {
                        ScheduleState::Active => "active",
                        ScheduleState::Unfunded => "unfunded",
                        ScheduleState::Ended => "ended",
                        ScheduleState::Cancelled => "cancelled",
                    },
                    "stop": match x.stop { Stop::Payer => "payer", Stop::Nobody => "nobody" },
                    "exits": exits,
                }));
            }
            (404, json!({ "error": "not found" }))
        }
    }
}

fn serve(mut s: TcpStream, ix: &Arc<Mutex<Index>>, network: &str) {
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let mut buf = [0u8; 4096];
    let n = s.read(&mut buf).unwrap_or(0);
    let head = String::from_utf8_lossy(&buf[..n]);
    let mut parts = head.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/");
    let (code, body) = if method == "OPTIONS" {
        (204, Value::Null)
    } else if method != "GET" {
        (405, json!({ "error": "read-only" }))
    } else {
        let ix = ix.lock().unwrap();
        route(&ix, network, path)
    };
    let text = if body.is_null() { String::new() } else { body.to_string() };
    let reason = match code { 200 => "OK", 204 => "No Content", 404 => "Not Found", _ => "Method Not Allowed" };
    let _ = write!(
        s,
        "HTTP/1.1 {code} {reason}\r\ncontent-type: application/json\r\naccess-control-allow-origin: *\r\naccess-control-allow-methods: GET, OPTIONS\r\ncache-control: public, max-age=3\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
        text.len()
    );
}

fn main() {
    let chain: u32 = match std::env::var("ZYN_CHAIN_ID").ok().and_then(|v| v.parse().ok()) {
        Some(c) => c,
        None => {
            eprintln!("zynscan: ZYN_CHAIN_ID is required — it names the chain to serve (26460 mainnet, 212 testnet)");
            std::process::exit(1)
        }
    };
    let data = match std::env::var("ZYN_SCAN_DATA").ok().filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => {
            eprintln!("zynscan: ZYN_SCAN_DATA is required — the node's data directory, which holds journal/");
            std::process::exit(1)
        }
    };
    let node = env("ZYN_SCAN_NODE", "http://127.0.0.1:8499");
    let listen = env("ZYN_SCAN_LISTEN", "127.0.0.1:8090");
    let network = env("ZYN_SCAN_NETWORK", "testnet");
    let refresh: u64 = env("ZYN_SCAN_REFRESH", "5").parse().unwrap_or(5).max(1);
    let max_io: u32 = env("ZYN_MAX_IO", "").parse().unwrap_or(zynzapd::object_verify::DEFAULT_MAX_IO);

    let ix = Arc::new(Mutex::new(Index::new(chain, max_io, data)));
    refresh_shared(&ix, &node);
    {
        let i = ix.lock().unwrap();
        eprintln!(
            "zynscan: chain {chain} ({network}) — {} epochs, {} records replayed; serving {listen}{}",
            i.epochs.len(),
            i.txs.len(),
            i.error.as_ref().map(|e| format!(" (warning: {e})")).unwrap_or_default()
        );
    }
    {
        let ix = ix.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(refresh));
            refresh_shared(&ix, &node);
        });
    }
    let listener = TcpListener::bind(&listen).unwrap_or_else(|e| {
        eprintln!("zynscan: cannot listen on {listen}: {e}");
        std::process::exit(1)
    });
    for s in listener.incoming().flatten() {
        let ix = ix.clone();
        let network = network.clone();
        std::thread::spawn(move || serve(s, &ix, &network));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A holder's operation says what kind it was and nothing about who or
    /// how much: the whole privacy line of this binary, pinned.
    #[test]
    fn a_holders_operation_publishes_no_account_or_amount() {
        let op = Op::CurveTrade {
            trader: [0xA1; 32],
            program: zyn_vm::program::curve_trade(),
            token: [0x77; 32],
            buy: true,
            amount_in: zyn_vm::Fixed::whole(3),
            min_out: zyn_vm::Fixed::ZERO,
            inputs: vec![],
            change: vec![],
            nonce: [9; 32],
        };
        let (kind, operator, detail) = describe(&op, &[]);
        assert_eq!(kind, "Curve trade");
        assert!(!operator);
        let text = detail.to_string();
        assert!(!text.contains(&hex(&[0xA1; 32])), "the trader must not appear: {text}");
        assert!(!text.contains("3000000000000000000"), "the amount must not appear: {text}");
        assert!(text.contains(&hex(&[0x77; 32])), "the public token does");
    }

    /// Holder lending shows as "Lending" and nothing else: a refusal's reason
    /// or the note counts would say what was attempted.
    #[test]
    fn holder_lending_shows_no_reason_and_no_note_counts() {
        let op = Op::LendRemoveCollateral {
            borrower: [0xB0; 32],
            program: zyn_vm::program::lend_collateral(),
            position: [0x55; 32],
            amount: zyn_vm::Fixed::whole(1),
            nonce: [3; 32],
        };
        let (kind, operator, detail) = describe(&op, &[]);
        assert_eq!((kind, operator, detail), ("Lending", false, Value::Null));
        let why = Some("that would leave the position over its maximum".to_string());
        assert_eq!(redact(kind, operator, why.clone(), 0, 0), (Some("refused".into()), None, None));
        assert_eq!(redact(kind, operator, None, 1, 1), (None, None, None));
        // Everything else keeps its reason and counts.
        assert_eq!(redact("Swap", false, why.clone(), 1, 2), (why, Some(1), Some(2)));
    }

    /// A node that takes its full timeout to answer used to hold the
    /// index's lock for it, and every API request waited behind.
    #[test]
    fn the_api_answers_while_the_node_is_slow() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let node = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
        // A node that takes connections and never answers.
        std::thread::spawn(move || {
            let held: Vec<_> = l.incoming().flatten().collect();
            drop(held);
        });
        let dir = std::env::temp_dir().join(format!("zynscan-slow-{}", std::process::id()));
        let ix = Arc::new(Mutex::new(Index::new(212, 16, dir)));
        let shared = ix.clone();
        std::thread::spawn(move || refresh_shared(&shared, &node));
        std::thread::sleep(std::time::Duration::from_millis(300));
        let start = std::time::Instant::now();
        let (code, _) = route(&ix.lock().unwrap(), "testnet", "/api/summary");
        assert_eq!(code, 200);
        assert!(start.elapsed() < std::time::Duration::from_millis(200), "{:?}", start.elapsed());
    }

    /// Zyn Pay shows only what kind of intent it was, like a transfer; the
    /// operator's pay clock shows its time, like the lending clock.
    #[test]
    fn pay_ops_show_only_their_kind_and_the_clock_its_time() {
        use zyn_vm::program;
        let (payer, payee, asset, id) = ([0xA1; 32], [0x5E; 32], [0xB1; 32], [0x77; 32]);
        let amount = zyn_vm::Fixed::whole(3);
        let ops = [
            (
                Op::PayCreate {
                    payer, program: program::pay_create(), payee, asset, amount, every: objectvm::pay::Every::Months(1),
                    first_due: 1_793_491_200, periods: Some(12), fund_periods: 2, reference: [1; 32], nonce: [2; 32], inputs: vec![], change: vec![],
                },
                "Scheduled payment",
            ),
            (Op::PayTopUp { payer, program: program::pay_manage(), schedule: id, periods: 2, inputs: vec![], change: vec![] }, "Top-up"),
            (Op::PayCancel { payer, program: program::pay_manage(), schedule: id }, "Schedule cancelled"),
            (
                Op::PayOnce { payer, program: program::pay_once(), payee, asset, amount, reference: [1; 32], nonce: [2; 32], inputs: vec![], change: vec![] },
                "Payment",
            ),
            (Op::PayRefund { payee, program: program::pay_refund(), payment: id, amount, inputs: vec![], change: vec![] }, "Refund"),
        ];
        for (op, label) in &ops {
            assert_eq!(describe(op, &[]), (*label, false, Value::Null));
        }
        let clock = Op::PayClock { program: program::pay_clock(), at: 1_793_491_200 };
        assert_eq!(describe(&clock, &[]), ("Pay clock", true, json!({ "at": 1_793_491_200u64 })));
    }

    #[test]
    fn a_journal_replays_into_epochs_and_transactions() {
        let dir = std::env::temp_dir().join(format!("zynscan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut j = zyn::journal::Journal::open(&dir, 212).unwrap();
        let mut vm = zynzapd::object_verify::fresh(212, 16);
        let ops = [
            Op::SetFees { program: zyn_vm::program::configure_fees(), bridge_bps: 50 },
            Op::Seal,
            Op::SetCurveTerms { program: zyn_vm::program::configure_curves(), fee_bps: 100, bond: zyn_vm::Fixed::ZERO },
        ];
        let mut epoch = 0;
        for op in ops {
            let enc = zyn_vm::verify::encode_authorized::<ObjectVm>(&zyn_vm::verify::Authorized::operator(op.clone()));
            let seq = vm.seq() + 1;
            j.record(epoch, seq, &enc).unwrap();
            let r = vm.apply_committed(seq, &op, &enc);
            assert!(!ObjectVm::rejected(&r[0]), "{r:?}");
            if ObjectVm::sealed(&r).is_some() {
                epoch += 1;
            }
        }
        j.sync().unwrap();
        let mut ix = Index::new(212, 16, dir.clone());
        ix.ingest().unwrap();
        assert_eq!(ix.epochs.len(), 2, "one sealed epoch and the open one");
        assert!(ix.epochs[&0].root.is_some() && ix.epochs[&1].root.is_none());
        let (_, v) = route(&ix, "testnet", "/api/epoch/0");
        assert_eq!(v["txs"], 1);
        assert_eq!(v["transactions"][0]["kind"], "Fees set");
        assert_eq!(v["transactions"][0]["detail"]["bridge_bps"], 50);
        let (_, t) = route(&ix, "testnet", "/api/txs");
        assert_eq!(t.as_array().unwrap().len(), 2, "seals are not listed as transactions");
        // Picking up new records later, without replaying what it has.
        let op = Op::SetFees { program: zyn_vm::program::configure_fees(), bridge_bps: 60 };
        let enc = zyn_vm::verify::encode_authorized::<ObjectVm>(&zyn_vm::verify::Authorized::operator(op));
        j.record(1, vm.seq() + 1, &enc).unwrap();
        j.sync().unwrap();
        ix.ingest().unwrap();
        assert_eq!(route(&ix, "testnet", "/api/txs").1.as_array().unwrap().len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Solana signature finds the deposit it made, the deposit names its
    /// coin and the claim that took it, and the claim names the deposit —
    /// with no account anywhere in what is served.
    #[test]
    fn a_solana_signature_finds_its_deposit_and_the_claim() {
        use zyn_vm::note_enc::{seal, viewing_public, StaticSecret};
        let dir = std::env::temp_dir().join(format!("zynscan-bridge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut j = zyn::journal::Journal::open(&dir, 212).unwrap();
        let mut vm = zynzapd::object_verify::fresh(212, 16);
        let sig = "5VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tEvKMs9JdXn6JWb4FWkVZTH9c";
        let sol = objectvm::bridge::asset_of(b"solana", b"");
        let (owner, secret) = ([0xA1; 32], [0x5E; 32]);
        let commitment = objectvm::bridge::deposit_commitment(&owner, &secret);
        let ops = [
            Op::RegisterBridged { program: zyn_vm::program::bridge_register(), network: b"solana".to_vec(), origin: vec![], decimals: 9 },
            Op::DepositCommitted { program: zyn_vm::program::deposit(), asset: sol, gross: zynzapd::sol_bridge::fixed_of(100_000_000), external_ref: zynzapd::sol_bridge::tx_ref(sig), commitment },
        ];
        let mut receipts = Vec::new();
        for op in ops {
            let enc = zyn_vm::verify::encode_authorized::<ObjectVm>(&zyn_vm::verify::Authorized::operator(op.clone()));
            let seq = vm.seq() + 1;
            j.record(0, seq, &enc).unwrap();
            receipts = vm.apply_committed(seq, &op, &enc);
            assert!(!ObjectVm::rejected(&receipts[0]), "{receipts:?}");
        }
        j.sync().unwrap();
        let mut ix = Index::new(212, 16, dir.clone());
        ix.ingest().unwrap();

        let (code, found) = route(&ix, "testnet", &format!("/api/solana/{sig}"));
        assert_eq!(code, 200, "{found}");
        let seq = found["seq"].as_u64().unwrap();
        let (_, tx) = route(&ix, "testnet", &format!("/api/tx/{seq}"));
        assert_eq!(tx["kind"], "Bridge deposit");
        assert_eq!(tx["detail"]["coin"], "SOL.zy");
        assert_eq!(tx["detail"]["source"], hex(&zynzapd::sol_bridge::tx_ref(sig)));
        assert_eq!(tx["claimed_in"], Value::Null, "not claimed yet");
        assert_eq!(route(&ix, "testnet", "/api/solana/4uQeVj5tqViQh7yWWGStvkEG1Zmhx6uasJtWCJziofM2xZ3m8yHGa3a8z1iRsMk7nnbmfxDm9BcFqahE6EBV8HVb").0, 404, "another signature finds nothing");
        assert_eq!(route(&ix, "testnet", "/api/solana/not-a-signature").0, 400);
        // Pinned for the pages that compute it (Zyn Lend's track.js, ZynScan's
        // solanaRef): SHA-256 over 0x00, the domain and the signature's text.
        assert_eq!(hex(&zynzapd::sol_bridge::tx_ref(sig)), "e8649289550e63f40323372733f719829647bcba16c973bf9eb9620c1fe327b7");
        let vault: [u8; 20] = [0xe1, 0x7b, 0xb5, 0x94, 0x3b, 0x34, 0x13, 0x3f, 0x6a, 0x8a, 0x5d, 0x22, 0x1b, 0xe4, 0xed, 0x94, 0x93, 0xb3, 0xef, 0x27];
        assert_eq!(hex(&zynzapd::eth_bridge::deposit_ref(11155111, &vault, 2, 7)), "8882f15f2e084ee02b366814462d2ffbb1c89a56fdc93f41c955da029cb6f650");

        // The claim, by the depositor: linked both ways, the account nowhere.
        let net = receipts.iter().find_map(|r| match r { Receipt::DepositWaiting { amount, .. } => Some(*amount), _ => None }).unwrap();
        let enc = seal(&viewing_public(&StaticSecret::from([0x11; 32])), StaticSecret::from([0x42; 32]), b"n").unwrap();
        let claim = Op::ClaimDeposit {
            owner,
            program: zyn_vm::program::claim(),
            secret,
            asset: sol,
            output: objectvm::Output { note: zyn_vm::object::Note { asset: sol, amount: net, owner, nonce: [7; 32] }, enc },
        };
        let mut detail = describe(&claim, &[]).2;
        ix.bridge_links(&claim, &[], 99, &mut detail);
        ix.txs.insert(99, Tx { seq: 99, epoch: 0, kind: "Bridge deposit claimed", operator: false, ok: true, refusal: None, created: Some(1), spent: Some(0), detail });
        let (_, tx) = route(&ix, "testnet", &format!("/api/tx/{seq}"));
        assert_eq!(tx["claimed_in"], 99);
        let (_, c) = route(&ix, "testnet", "/api/tx/99");
        assert_eq!(c["deposits"], json!([seq]));
        assert_eq!(c["detail"]["coin"], "SOL.zy");
        assert!(!c.to_string().contains(&hex(&owner)) && !tx.to_string().contains(&hex(&owner)), "no account: {c} {tx}");
        assert!(!tx.to_string().contains("100000000"), "no amount: {tx}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A withdrawal is found by its exit commitment, names the settlement
    /// once there is one, and the settlement names the withdrawal and the
    /// payout on the coin's own chain — with no account, amount or address.
    #[test]
    fn a_withdrawal_finds_its_settlement_and_payout() {
        let dir = std::env::temp_dir().join(format!("zynscan-exit-{}", std::process::id()));
        let mut ix = Index::new(212, 16, dir);
        let eth = objectvm::bridge::asset_of(b"eip155:11155111", b"");
        ix.coins.insert(eth, "ETH.zy");
        let destination = [0xD5; 32];
        let holder = [0xA1; 32];
        let withdraw = Op::Withdraw {
            holder,
            program: zyn_vm::program::withdraw(),
            inputs: vec![],
            asset: eth,
            amount: zyn_vm::Fixed::whole(2),
            destination,
            outputs: vec![],
        };
        // As ingest records it: the exit, made by transaction 7.
        ix.vm.exits.push(objectvm::PendingExit { asset: eth, amount: zyn_vm::Fixed::whole(2), destination, since_epoch: 3, paid_by: None });
        ix.exit_tx.push(7);
        let (kind, _, mut detail) = describe(&withdraw, &[]);
        assert_eq!(kind, "Withdrawal");
        ix.bridge_links(&withdraw, &[], 7, &mut detail);
        ix.txs.insert(7, Tx { seq: 7, epoch: 3, kind, operator: false, ok: true, refusal: None, created: Some(0), spent: Some(1), detail });

        let (code, found) = route(&ix, "testnet", &format!("/api/exit/{}", hex(&destination)));
        assert_eq!(code, 200, "{found}");
        assert_eq!((found["withdrawn_in"].clone(), found["epoch"].clone(), found["paid_in"].clone(), found["payout"].clone()), (json!(7), json!(3), Value::Null, Value::Null));
        assert_eq!(found["coin"], "ETH.zy");
        assert_eq!(route(&ix, "testnet", "/api/tx/7").1["paid_in"], Value::Null, "not paid yet");

        // The bridge settles it with the Ethereum transaction's hash.
        let payout = [0xEE; 32];
        ix.vm.exits[0].paid_by = Some(payout);
        let settle = Op::SettleExit { program: zyn_vm::program::settle_exit(), index: 0, txid: payout };
        let mut detail = describe(&settle, &[]).2;
        ix.bridge_links(&settle, &[], 9, &mut detail);
        ix.txs.insert(9, Tx { seq: 9, epoch: 4, kind: "Exit paid", operator: true, ok: true, refusal: None, created: Some(0), spent: Some(0), detail });
        let (_, s) = route(&ix, "testnet", "/api/tx/9");
        assert_eq!((s["detail"]["coin"].clone(), s["detail"]["payout"].clone(), s["detail"]["withdrawn_in"].clone()), (json!("ETH.zy"), json!(hex(&payout)), json!(7)));
        assert!(s["detail"].get("zcash_txid").is_none(), "an ETH payout is not a Zcash transaction: {s}");
        assert_eq!(route(&ix, "testnet", "/api/tx/7").1["paid_in"], 9);
        let found = route(&ix, "testnet", &format!("/api/exit/{}", hex(&destination))).1;
        assert_eq!((found["paid_in"].clone(), found["payout"].clone()), (json!(9), json!(hex(&payout))));

        // What anyone else sees of the withdrawal: its coin, nothing more.
        let w = route(&ix, "testnet", "/api/tx/7").1.to_string();
        assert!(!w.contains(&hex(&holder)) && !w.contains(&hex(&destination)) && !w.contains("2000000000000000000"), "{w}");
        let by_payout = route(&ix, "testnet", &format!("/api/payout/0x{}", hex(&payout))).1;
        assert_eq!((by_payout["withdrawn_in"].clone(), by_payout["paid_in"].clone()), (json!(7), json!(9)));
        assert_eq!(route(&ix, "testnet", &format!("/api/exit/{}", hex(&[0x01; 32]))).0, 404);
        assert_eq!(route(&ix, "testnet", "/api/exit/zz").0, 400);
        assert_eq!(route(&ix, "testnet", &format!("/api/ref/{}", hex(&[0x02; 32]))).0, 404);
    }

    fn lock_schedule(public: bool, payout: [u8; 32], refund: [u8; 32]) -> objectvm::pay::Schedule {
        use objectvm::pay::{Every, Schedule, ScheduleExt, ScheduleState, Stop};
        Schedule {
            payer: [0xB1; 32],
            payee: [0; 32],
            asset: [0x2E; 32],
            amount: zyn_vm::Fixed(30_000_000_000_000_000),
            every: Every::Months(1),
            first_due: 1_800_000_000,
            index: 2,
            remaining: Some(4),
            pot: zyn_vm::Fixed::ZERO,
            reference: [0; 32],
            state: ScheduleState::Active,
            ext: Some(ScheduleExt { payout, refund, stop: Stop::Payer, public }),
        }
    }

    /// A lock's terms and its paid releases are public by id; where it pays,
    /// who funded it and who may stop it by name never are.
    #[test]
    fn lock_route_shows_public_terms_and_never_destinations() {
        let dir = std::env::temp_dir().join(format!("zynscan-lock-{}", std::process::id()));
        let mut ix = Index::new(212, 16, dir);
        let (payout, refund, id) = ([0xD1; 32], [0xD2; 32], [0x1D; 32]);
        ix.vm.market.pay.schedules.insert(id, lock_schedule(true, payout, refund));
        let exit = |destination, amount: i128, paid_by| objectvm::PendingExit { asset: [0x2E; 32], amount: zyn_vm::Fixed(amount), destination, since_epoch: 3, paid_by };
        ix.vm.exits.push(exit([0xAA; 32], 5, None)); // someone else's
        // The lock's commitment but another asset: never listed.
        ix.vm.exits.push(objectvm::PendingExit { asset: [0x99; 32], amount: zyn_vm::Fixed(7), destination: payout, since_epoch: 3, paid_by: None });
        ix.vm.exits.push(exit(payout, 30_000_000_000_000_000, Some([0xEE; 32])));
        ix.vm.exits.push(exit(payout, 30_000_000_000_000_000, None));
        ix.vm.exits.push(exit(refund, 60_000_000_000_000_000, None));

        let (code, v) = route(&ix, "testnet", &format!("/api/lock/{}", hex(&id)));
        assert_eq!(code, 200, "{v}");
        assert_eq!(v["id"], hex(&id));
        assert_eq!(v["amount"], "30000000000000000");
        assert_eq!(v["every"], json!({ "months": 1 }));
        assert_eq!((v["first_due"].clone(), v["periods"].clone(), v["index"].clone()), (json!(1_800_000_000u64), json!(4), json!(2)));
        assert_eq!(v["released"], "60000000000000000");
        assert_eq!((v["state"].clone(), v["stop"].clone()), (json!("active"), json!("payer")));
        assert_eq!(v["exits"], json!([
            { "index": 2, "amount": "30000000000000000", "kind": "release", "paid_by": hex(&[0xEE; 32]) },
            { "index": 3, "amount": "30000000000000000", "kind": "release", "paid_by": null },
            { "index": 4, "amount": "60000000000000000", "kind": "refund", "paid_by": null },
        ]));
        let text = v.to_string();
        for secret in [hex(&payout), hex(&refund), hex(&[0xB1; 32])] {
            assert!(!text.contains(&secret), "{text}");
        }
        for key in ["payout", "refund", "payer", "destination"] {
            assert!(v.get(key).is_none(), "{key} must not be served: {text}");
        }
        assert_eq!(route(&ix, "testnet", &format!("/api/lock/{}", hex(&[0x01; 32]))).0, 404);
        assert_eq!(route(&ix, "testnet", "/api/lock/zz").0, 400);
    }

    #[test]
    fn lock_route_hides_non_public_schedules() {
        let dir = std::env::temp_dir().join(format!("zynscan-lock-private-{}", std::process::id()));
        let mut ix = Index::new(212, 16, dir);
        let (hidden, plain) = ([0x1E; 32], [0x1F; 32]);
        ix.vm.market.pay.schedules.insert(hidden, lock_schedule(false, [0xD1; 32], [0xD2; 32]));
        let mut ordinary = lock_schedule(true, [0; 32], [0; 32]);
        ordinary.ext = None; // a PayCreate schedule has no extension
        ix.vm.market.pay.schedules.insert(plain, ordinary);
        assert_eq!(route(&ix, "testnet", &format!("/api/lock/{}", hex(&hidden))).0, 404);
        assert_eq!(route(&ix, "testnet", &format!("/api/lock/{}", hex(&plain))).0, 404);
    }

    #[test]
    fn pay_fund_is_labelled_without_details() {
        let op = Op::PayFund {
            program: zyn_vm::program::pay_fund(),
            terms: objectvm::pay::PayTerms {
                payer: [0xB1; 32],
                asset: [0x2E; 32],
                amount: zyn_vm::Fixed(30_000_000_000_000_000),
                every: objectvm::pay::Every::Days(1),
                first_due: 0,
                periods: Some(1),
                reference: [0; 32],
                nonce: [0; 32],
                ext: objectvm::pay::ScheduleExt { payout: [0xD1; 32], refund: [0xD2; 32], stop: objectvm::pay::Stop::Nobody, public: true },
            },
            gross: zyn_vm::Fixed::ZERO,
            external_ref: [0x55; 32],
        };
        assert_eq!(describe(&op, &[]), ("Pay funded", true, Value::Null));
    }

    /// The default lock pays and refunds to one address, but each destination
    /// is committed with its own salt (as the node draws them), so the two
    /// commitments differ and an exit is told apart by which one it names.
    #[test]
    fn lock_route_labels_refunds_when_payout_and_refund_share_an_address() {
        use zynzapd::settle::{zcash_commitment, ZcashDestination};
        let dir = std::env::temp_dir().join(format!("zynscan-lock-shared-{}", std::process::id()));
        let mut ix = Index::new(212, 16, dir);
        let address = ZcashDestination::Transparent(zcash_transparent::address::TransparentAddress::PublicKeyHash([7; 20]));
        let payout = zcash_commitment(&address, &[0x01; 32]);
        let refund = zcash_commitment(&address, &[0x02; 32]);
        assert_ne!(payout, refund);
        let id = [0x1D; 32];
        ix.vm.market.pay.schedules.insert(id, lock_schedule(true, payout, refund));
        let exit = |destination| objectvm::PendingExit { asset: [0x2E; 32], amount: zyn_vm::Fixed(30_000_000_000_000_000), destination, since_epoch: 3, paid_by: None };
        ix.vm.exits.push(exit(payout));
        ix.vm.exits.push(exit(refund));
        // An ordinary withdrawal to the same address, with its own salt.
        ix.vm.exits.push(exit(zcash_commitment(&address, &[0x03; 32])));
        let (code, v) = route(&ix, "testnet", &format!("/api/lock/{}", hex(&id)));
        assert_eq!(code, 200, "{v}");
        let kinds: Vec<(Value, Value)> = v["exits"].as_array().unwrap().iter().map(|e| (e["index"].clone(), e["kind"].clone())).collect();
        assert_eq!(kinds, vec![(json!(0), json!("release")), (json!(1), json!("refund"))]);
    }
}
