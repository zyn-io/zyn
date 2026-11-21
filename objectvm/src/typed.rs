//! How each intent is shown to a wallet before it is signed: **S13**.
//!
//! A wallet displays these names and these values, so this file is the object
//! ledger's interface at the one moment a holder decides anything. Every op has
//! a rendering here, operator ops included: nothing signs those with a wallet,
//! but a total function leaves no gap to fill in wrongly later.
//!
//! # The rules
//!
//! These are the field names, and they travel into signatures already given:
//! renaming a field, reordering fields or changing a type is a version bump
//! (a new activation epoch), never a cosmetic change.
//!
//! - **The struct is named after the op** (`Swap`, `LendOpen`, ...).
//! - **The signing account comes first**, under the Rust field's name in
//!   camelCase (`trader`, `seller`, `borrower`). Operator ops have none.
//! - **Then `program`**, the rule the op claims to obey, as `bytes32`.
//! - **Then every other field, in wire order**, named as the Rust field in
//!   camelCase. A `u8`, `u32` or `u64` is a `uint256`, a flag is a `bool`, a
//!   hash, account or asset id is a `bytes32`, raw bytes are `bytes`.
//! - **An amount carries its asset and its scale.** When the intent names the
//!   asset the amount is denominated in, the amount is an
//!   `Amount(bytes32 asset,int256 amount,uint256 decimals)` and the asset field
//!   is folded into it (`PlaceOffer.priceAmount` holds `priceAsset`). When the
//!   asset is fixed by an object the intent names instead (a pool's side, a
//!   position's debt, a launch's quote), the amount is
//!   `Units(int256 amount,uint256 decimals)`, and the object is a field of its
//!   own: a wallet resolves it from that object. `decimals` is always
//!   [`FIXED_DECIMALS`] (every objectvm amount is 18-decimal fixed point), so
//!   `amount / 10^decimals` is the value for any wallet.
//! - **Notes consumed** are `Input(bytes32 commitment,bytes32 nullifier)[]`.
//! - **Notes created** are `Note(bytes32 owner,Amount value)` (one) or
//!   `Note[]`. Witness-locked outputs are
//!   `LockedNote(bytes32 owner,Amount value,bytes32 nullifier)[]`.
//! - **Lists of structs** declare their element type even when empty, so a
//!   rendering's type string is the same for every intent of its op.
//! - **A route** is `Hop(string venue,bytes32 id,bool sellA)[]`, `venue` one of
//!   `pool`, `curveSell`, `curveBuy`; `sellA` is false for curve hops.
//! - **A proof** is `ProofStep(bytes32 sibling,bool nodeIsRight)[]`; a
//!   proposal's payment is `Payment(bytes32 to,Amount value)[]` with zero or
//!   one entry; posted prices are `Price(bytes32 asset,int256 usd,uint256
//!   decimals)[]`; a witness certificate is `Cosig(uint256 index,bytes
//!   signature)[]`. A witnessed spend's body is flattened into its intent:
//!   `spender, witness, inputs, outputs`.
//! - **Last, `intentHash`**: the SHA-256 of the canonical encoding
//!   (`encode_intent`). It is what makes an EIP-712 signature bind the whole
//!   intent, including the one thing the readable fields leave out.
//!
//! # What is left out, and why it may be
//!
//! A created note's `nonce` and its sealed copy (`enc`: `epk`, ciphertext),
//! and the `enc` of an operator's deposit or mint. They decide whether the
//! owner can find and open the note, never who owns it, what asset it is or
//! how much (the commitment is over owner, asset, amount and nonce, and only
//! the owner's signature spends it). They are bound by `intentHash`, and a
//! wallet that built them checks its own (Nap opens every note it sends to
//! itself before it asks for approval). `objectvm/tests/typed_intent.rs`
//! proves, op by op, that changing any other byte of an intent changes the
//! readable rendering.
//!
//! # What an EVM prompt still cannot show (C-9)
//!
//! Two things a field-complete rendering leaves to the wallet, which an EVM
//! wallet (MetaMask and the like) cannot check:
//!
//! - **A withdrawal's destination** is `destination`, a commitment to the
//!   address and a salt. The prompt shows the commitment, never the address,
//!   so a front end that swapped it would show a prompt that looks right.
//! - **The signer's own outputs' delivery data.** Change sealed to a key the
//!   signer does not hold is still the signer's note, but their wallet never
//!   finds it.
//!
//! [`evm_unshown`] lists both for an op, and [`evm_prompt_vouched`] refuses
//! unless the app handing the frame to an EVM wallet computed every
//! destination itself and built and opened every output addressed to the
//! signer. Nap and the SDK must pass an EVM frame on only when it holds.
//! Ed25519 frames are unaffected: Nap builds and checks both itself.
//!
//! # Validity window
//!
//! The frame's `validUntilEpoch` is not part of the op: EIP-712 wallets see it
//! beside the op in the `ZynIntent` wrapper (`zyn_vm::auth::typed_data`), and
//! Nap and the SDK show it with the fields. Ops that carry their own epoch
//! (`expiresAtEpoch`, `closesAtEpoch`, `untilEpoch`) render it as a field.
//!
//! # Activation
//!
//! Ed25519 frames, which Nap and the SDK sign, cover the canonical encoding,
//! so this rendering is display for them and changes no signature. EVM
//! frames sign the EIP-712 digest of the rendering, and replaying a journal
//! re-verifies them; so on chains 26460 and 212 the rendering EVM signatures
//! are checked against stays the opaque default until [`typed_from`]
//! (`u64::MAX` today) and is this one from then on. The devnet chains of
//! [`crate::NEW_RULES_FROM_GENESIS`] use this one from genesis; every other
//! chain id keeps the opaque default.

use sha2::{Digest, Sha256};
use zyn_vm::commit::{Hash, ProofStep};
use zyn_vm::eip712::{TypedData, Value};
use zyn_vm::spec::MicrochainVm;
use zyn_vm::Fixed;

use crate::{dao, route, witness, ObjectVm, Op, Output};

/// The scale of every objectvm amount: `Fixed` is 18-decimal fixed point.
pub const FIXED_DECIMALS: u64 = 18;

/// First epoch at which EVM signatures on mainnet (26460) are checked against
/// this rendering. Until then they are checked against the opaque default, as
/// they always were. Set it after a journal scan, like the other activations.
pub const MAINNET_TYPED_FROM: u64 = u64::MAX;
/// The same for testnet 212.
pub const TESTNET_TYPED_FROM: u64 = u64::MAX;

/// First epoch at which `chain_id` checks EVM signatures against the typed
/// rendering. The devnet chains of [`crate::NEW_RULES_FROM_GENESIS`] do from
/// genesis; every other chain id keeps the opaque rendering, as every chain
/// did before this build, until a constant names it (C-8).
pub fn typed_from(chain_id: u32) -> u64 {
    match chain_id {
        26460 => MAINNET_TYPED_FROM,
        212 => TESTNET_TYPED_FROM,
        c if crate::new_rules_from_genesis(c) => 0,
        _ => u64::MAX,
    }
}

/// The rendering `chain_id` checks EVM signatures against at `epoch`.
pub fn signed_rendering(chain_id: u32, epoch: u64, op: &Op) -> TypedData {
    if epoch >= typed_from(chain_id) {
        typed_intent(op)
    } else {
        // Before activation: Zyn Pay's own rendering for the five ops a
        // payer or payee signs (what testnet's EVM signatures cover), the
        // opaque default for everything else.
        pay_rendering(op).unwrap_or_else(|| opaque(op))
    }
}

/// The trait's default rendering, reproduced: one `bytes32`, the SHA-256 of
/// the canonical encoding. What EVM signatures on 26460 and 212 cover before
/// [`typed_from`].
pub fn opaque(op: &Op) -> TypedData {
    TypedData::new("OpaqueIntent").field("intent", Value::Bytes32(intent_hash(op)))
}

/// SHA-256 of `encode_intent`: the `intentHash` field.
pub fn intent_hash(op: &Op) -> Hash {
    let mut h = Sha256::new();
    h.update(ObjectVm::encode_intent(op));
    h.finalize().into()
}

/// The full rendering: [`readable`] plus `intentHash`.
pub fn typed_intent(op: &Op) -> TypedData {
    readable(op).field("intentHash", Value::Bytes32(intent_hash(op)))
}

/// Zyn Pay's own EIP-712 rendering for the five ops a payer or payee signs.
/// It shipped with Pay (Oct 2026), before S13's renderings, and EVM
/// signatures on testnet cover it, so it is what those ops are signed as
/// until [`typed_from`]; from then on they are signed as [`typed_intent`],
/// like every other op. `None` for every other op.
///
/// An EVM wallet's signature covers only this typed data, so each pay
/// struct also carries `intent`, the same digest of the whole encoded op
/// the opaque form uses. That binds the notes spent and the change made:
/// a relayer holding the signature cannot swap in other notes of the
/// signer's or pay the change to itself, and an exact replay fails
/// because its inputs are already spent.
pub fn pay_rendering(intent: &Op) -> Option<TypedData> {
    fn word(b: &[u8; 32]) -> Value {
        Value::Bytes32(*b)
    }
    let uint = |n: u32| Value::uint(u64::from(n));
    let digest: [u8; 32] = Sha256::digest(ObjectVm::encode_intent(intent)).into();
    let bound = |t: TypedData| t.field("intent", Value::Bytes32(digest));
    Some(match intent {
        Op::PayCreate { payer, payee, asset, amount, every, first_due, periods, fund_periods, reference, nonce, .. } => {
            let (unit, count) = match every {
                crate::pay::Every::Days(n) => ("days", *n),
                crate::pay::Every::Months(n) => ("months", *n),
            };
            bound(
                TypedData::new("ZynPayCreate")
                    .field("payer", word(payer))
                    .field("payee", word(payee))
                    .field("asset", word(asset))
                    .field("amountPerPeriod", Value::int(amount.0))
                    .field("everyUnit", Value::String(unit.to_string()))
                    .field("everyCount", uint(count))
                    .field("firstDue", Value::uint(*first_due))
                    // 0 means until cancelled (`periods: None`).
                    .field("periods", uint(periods.unwrap_or(0)))
                    .field("fundPeriods", uint(*fund_periods))
                    .field("reference", word(reference))
                    .field("nonce", word(nonce)),
            )
        }
        Op::PayTopUp { payer, schedule, periods, .. } => bound(
            TypedData::new("ZynPayTopUp")
                .field("payer", word(payer))
                .field("schedule", word(schedule))
                .field("addPeriods", uint(*periods)),
        ),
        Op::PayCancel { payer, schedule, .. } => bound(TypedData::new("ZynPayCancel").field("payer", word(payer)).field("schedule", word(schedule))),
        Op::PayOnce { payer, payee, asset, amount, reference, nonce, .. } => bound(
            TypedData::new("ZynPayOnce")
                .field("payer", word(payer))
                .field("payee", word(payee))
                .field("asset", word(asset))
                .field("amount", Value::int(amount.0))
                .field("reference", word(reference))
                .field("nonce", word(nonce)),
        ),
        Op::PayRefund { payee, payment, amount, .. } => bound(
            TypedData::new("ZynPayRefund")
                .field("payee", word(payee))
                .field("payment", word(payment))
                .field("amount", Value::int(amount.0)),
        ),
        _ => return None,
    })
}


// ---- value shapes ---------------------------------------------------------

fn every_parts(e: crate::pay::Every) -> (&'static str, u32) {
    match e {
        crate::pay::Every::Days(n) => ("days", n),
        crate::pay::Every::Months(n) => ("months", n),
    }
}

fn b32(h: &[u8; 32]) -> Value {
    Value::Bytes32(*h)
}

fn uint(v: u64) -> Value {
    Value::uint(v)
}

fn amount_struct(asset: &[u8; 32], v: Fixed) -> TypedData {
    TypedData::new("Amount")
        .field("asset", b32(asset))
        .field("amount", Value::int(v.0))
        .field("decimals", uint(FIXED_DECIMALS))
}

fn amount(asset: &[u8; 32], v: Fixed) -> Value {
    Value::Struct(amount_struct(asset, v))
}

fn units(v: Fixed) -> Value {
    Value::Struct(
        TypedData::new("Units")
            .field("amount", Value::int(v.0))
            .field("decimals", uint(FIXED_DECIMALS)),
    )
}

fn hashes(hs: &[[u8; 32]]) -> Value {
    Value::Array { elem_type: "bytes32".to_string(), items: hs.iter().map(b32).collect() }
}

/// A list of one struct type. `make` builds an item; the element type is
/// built from zeros, so an empty list still declares it (`StructArray`).
fn list<T>(items: &[T], zero: T, make: impl Fn(&T) -> TypedData) -> Value {
    Value::StructArray { elem: make(&zero), items: items.iter().map(make).collect() }
}

const Z: [u8; 32] = [0; 32];

fn input_struct(p: &(Hash, Hash)) -> TypedData {
    TypedData::new("Input").field("commitment", b32(&p.0)).field("nullifier", b32(&p.1))
}

fn inputs(pairs: &[(Hash, Hash)]) -> Value {
    list(pairs, (Z, Z), input_struct)
}

fn zero_output() -> Output {
    Output {
        note: zyn_vm::object::Note { asset: Z, amount: Fixed::ZERO, owner: Z, nonce: Z },
        enc: zyn_vm::note_enc::EncryptedNote { epk: Z, ciphertext: Vec::new() },
    }
}

fn note_struct(o: &Output) -> TypedData {
    TypedData::new("Note").field("owner", b32(&o.note.owner)).field("value", amount(&o.note.asset, o.note.amount))
}

fn note(o: &Output) -> Value {
    Value::Struct(note_struct(o))
}

fn notes(os: &[Output]) -> Value {
    list(os, zero_output(), note_struct)
}

fn locked(os: &[witness::LockedOutput]) -> Value {
    list(os, witness::LockedOutput { output: zero_output(), nullifier: Z }, |o| {
        TypedData::new("LockedNote")
            .field("owner", b32(&o.output.note.owner))
            .field("value", amount(&o.output.note.asset, o.output.note.amount))
            .field("nullifier", b32(&o.nullifier))
    })
}

fn proof(steps: &[ProofStep]) -> Value {
    list(steps, ProofStep { sibling: Z, node_is_right: false }, |s| {
        TypedData::new("ProofStep").field("sibling", b32(&s.sibling)).field("nodeIsRight", Value::Bool(s.node_is_right))
    })
}

fn hops(hs: &[route::Hop]) -> Value {
    let hop = |venue: &str, id: &[u8; 32], sell_a: bool| {
        TypedData::new("Hop")
            .field("venue", Value::String(venue.to_string()))
            .field("id", b32(id))
            .field("sellA", Value::Bool(sell_a))
    };
    list(hs, route::Hop::Pool { pool: Z, sell_a: false }, |h| match h {
        route::Hop::Pool { pool, sell_a } => hop("pool", pool, *sell_a),
        route::Hop::CurveSell { token } => hop("curveSell", token, false),
        route::Hop::CurveBuy { token } => hop("curveBuy", token, false),
    })
}

fn payment(p: &Option<dao::Payment>) -> Value {
    let items: Vec<dao::Payment> = p.iter().copied().collect();
    list(&items, dao::Payment { asset: Z, amount: Fixed::ZERO, to: Z }, |p| {
        TypedData::new("Payment").field("to", b32(&p.to)).field("value", amount(&p.asset, p.amount))
    })
}

fn prices(ps: &[([u8; 32], Fixed)]) -> Value {
    list(ps, (Z, Fixed::ZERO), |(a, p)| {
        TypedData::new("Price")
            .field("asset", b32(a))
            .field("usd", Value::int(p.0))
            .field("decimals", uint(FIXED_DECIMALS))
    })
}

fn cert(cs: &[witness::Cosig]) -> Value {
    list(cs, witness::Cosig { index: 0, signature: [0; 64] }, |c| {
        TypedData::new("Cosig").field("index", uint(c.index as u64)).field("signature", Value::Bytes(c.signature.to_vec()))
    })
}

/// An optional account as `bytes32[]` of none or one.
fn opt(a: &Option<[u8; 32]>) -> Value {
    hashes(&a.iter().copied().collect::<Vec<_>>())
}

fn serials(s: &[u32]) -> Value {
    Value::uints(s.iter().map(|v| *v as u64))
}

/// Every field that changes the outcome, named and typed, without
/// `intentHash`. The completeness test compares these.
pub fn readable(op: &Op) -> TypedData {
    let t = TypedData::new;
    let p = |program: &zyn_vm::program::ProgramId| b32(&program.0);
    match op {
        Op::Mint { asset, amount: v, owner, nonce } => t("Mint")
            .field("amount", amount(asset, *v))
            .field("owner", b32(owner))
            .field("nonce", b32(nonce)),
        Op::Spend { spender, program, inputs: i, outputs } => t("Spend")
            .field("spender", b32(spender))
            .field("program", p(program))
            .field("inputs", inputs(i))
            .field("outputs", notes(outputs)),
        Op::SettleExit { program, index, txid } => t("SettleExit")
            .field("program", p(program))
            .field("index", uint(*index as u64))
            .field("txid", b32(txid)),
        Op::Register { account, program, viewing } => t("Register")
            .field("account", b32(account))
            .field("program", p(program))
            .field("viewing", b32(viewing)),
        Op::Withdraw { holder, program, inputs: i, asset, amount: v, destination, outputs } => t("Withdraw")
            .field("holder", b32(holder))
            .field("program", p(program))
            .field("amount", amount(asset, *v))
            .field("destination", b32(destination))
            .field("inputs", inputs(i))
            .field("outputs", notes(outputs)),
        Op::Deposit { program, asset, amount: v, owner, nonce, enc: _, external_ref } => t("Deposit")
            .field("program", p(program))
            .field("amount", amount(asset, *v))
            .field("owner", b32(owner))
            .field("nonce", b32(nonce))
            .field("externalRef", b32(external_ref)),
        Op::PlaceOffer { seller, program, item, price_asset, price_amount, expires_at_epoch } => t("PlaceOffer")
            .field("seller", b32(seller))
            .field("program", p(program))
            .field("item", b32(item))
            .field("priceAmount", amount(price_asset, *price_amount))
            .field("expiresAtEpoch", uint(*expires_at_epoch)),
        Op::CancelOffer { seller, program, item } => t("CancelOffer")
            .field("seller", b32(seller))
            .field("program", p(program))
            .field("item", b32(item)),
        Op::TakeOffer { buyer, program, item, item_nullifier, payment: pay, outputs } => t("TakeOffer")
            .field("buyer", b32(buyer))
            .field("program", p(program))
            .field("item", b32(item))
            .field("itemNullifier", b32(item_nullifier))
            .field("payment", inputs(pay))
            .field("outputs", notes(outputs)),
        Op::CreatePool { provider, program, asset_a, asset_b, amount_a, amount_b, fee_bps, inputs: i, change, nonce } => t("CreatePool")
            .field("provider", b32(provider))
            .field("program", p(program))
            .field("amountA", amount(asset_a, *amount_a))
            .field("amountB", amount(asset_b, *amount_b))
            .field("feeBps", uint(*fee_bps as u64))
            .field("nonce", b32(nonce))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::AddLiquidity { provider, program, pool, amount_a, amount_b, min_shares, inputs: i, change, nonce } => t("AddLiquidity")
            .field("provider", b32(provider))
            .field("program", p(program))
            .field("pool", b32(pool))
            .field("amountA", units(*amount_a))
            .field("amountB", units(*amount_b))
            .field("minShares", units(*min_shares))
            .field("nonce", b32(nonce))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::RemoveLiquidity { provider, program, pool, shares, min_a, min_b, inputs: i, change, nonce } => t("RemoveLiquidity")
            .field("provider", b32(provider))
            .field("program", p(program))
            .field("pool", b32(pool))
            .field("shares", units(*shares))
            .field("minA", units(*min_a))
            .field("minB", units(*min_b))
            .field("nonce", b32(nonce))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::Swap { trader, program, pool, sell_a, amount_in, min_out, inputs: i, change, nonce } => t("Swap")
            .field("trader", b32(trader))
            .field("program", p(program))
            .field("pool", b32(pool))
            .field("sellA", Value::Bool(*sell_a))
            .field("amountIn", units(*amount_in))
            .field("minOut", units(*min_out))
            .field("nonce", b32(nonce))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::Claim { owner, program, claims, outputs } => t("Claim")
            .field("owner", b32(owner))
            .field("program", p(program))
            .field("claims", hashes(claims))
            .field("outputs", notes(outputs)),
        Op::CreateLaunch {
            creator,
            program,
            nonce,
            quote,
            total_supply,
            sale_supply,
            pool_supply,
            soft_cap,
            hard_cap,
            pool_bps,
            fee_bps,
            closes_at_epoch,
            meta,
        } => t("CreateLaunch")
            .field("creator", b32(creator))
            .field("program", p(program))
            .field("nonce", b32(nonce))
            .field("totalSupply", units(*total_supply))
            .field("saleSupply", units(*sale_supply))
            .field("poolSupply", units(*pool_supply))
            .field("softCap", amount(quote, *soft_cap))
            .field("hardCap", amount(quote, *hard_cap))
            .field("poolBps", uint(*pool_bps as u64))
            .field("feeBps", uint(*fee_bps as u64))
            .field("closesAtEpoch", uint(*closes_at_epoch))
            .field("meta", b32(meta)),
        Op::Commit { buyer, program, launch, amount: v, inputs: i, change, nonce } => t("Commit")
            .field("buyer", b32(buyer))
            .field("program", p(program))
            .field("launch", b32(launch))
            .field("amount", units(*v))
            .field("nonce", b32(nonce))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::SetFees { program, bridge_bps } => t("SetFees")
            .field("program", p(program))
            .field("bridgeBps", uint(*bridge_bps as u64)),
        Op::RegisterCollection { program, asset, creator, quote, fee_bps, cap } => t("RegisterCollection")
            .field("program", p(program))
            .field("asset", b32(asset))
            .field("creator", b32(creator))
            .field("quote", b32(quote))
            .field("feeBps", uint(*fee_bps as u64))
            .field("cap", uint(*cap as u64)),
        Op::DepositWithFee { program, asset, gross, amount: v, owner, nonce, enc: _, external_ref } => t("DepositWithFee")
            .field("program", p(program))
            .field("gross", amount(asset, *gross))
            .field("amount", amount(asset, *v))
            .field("owner", b32(owner))
            .field("nonce", b32(nonce))
            .field("externalRef", b32(external_ref)),
        Op::Redeem { holder, program, asset, inputs: i } => t("Redeem")
            .field("holder", b32(holder))
            .field("program", p(program))
            .field("asset", b32(asset))
            .field("inputs", inputs(i)),
        Op::List { seller, program, item, item_nullifier, price_asset, price_amount, expires_at_epoch, nonce } => t("List")
            .field("seller", b32(seller))
            .field("program", p(program))
            .field("item", b32(item))
            .field("itemNullifier", b32(item_nullifier))
            .field("priceAmount", amount(price_asset, *price_amount))
            .field("expiresAtEpoch", uint(*expires_at_epoch))
            .field("nonce", b32(nonce)),
        Op::MintItem { program, collection, serial, owner, nonce, enc: _ } => t("MintItem")
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("serial", uint(*serial as u64))
            .field("owner", b32(owner))
            .field("nonce", b32(nonce)),
        Op::CreateCurve { creator, program, nonce, quote, meta, inputs: i, change } => t("CreateCurve")
            .field("creator", b32(creator))
            .field("program", p(program))
            .field("nonce", b32(nonce))
            .field("quote", b32(quote))
            .field("meta", b32(meta))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::CurveTrade { trader, program, token, buy, amount_in, min_out, inputs: i, change, nonce } => t("CurveTrade")
            .field("trader", b32(trader))
            .field("program", p(program))
            .field("token", b32(token))
            .field("buy", Value::Bool(*buy))
            .field("amountIn", units(*amount_in))
            .field("minOut", units(*min_out))
            .field("nonce", b32(nonce))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::SetCurveTerms { program, fee_bps, bond } => t("SetCurveTerms")
            .field("program", p(program))
            .field("feeBps", uint(*fee_bps as u64))
            .field("bond", units(*bond)),
        Op::Route { trader, program, hops: h, amount_in, min_out, inputs: i, change, nonce } => t("Route")
            .field("trader", b32(trader))
            .field("program", p(program))
            .field("hops", hops(h))
            .field("amountIn", units(*amount_in))
            .field("minOut", units(*min_out))
            .field("nonce", b32(nonce))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::GateSale { program, collection, base } => t("GateSale")
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("base", uint(*base as u64)),
        Op::AllowBuyers { program, collection, keys } => t("AllowBuyers")
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("keys", hashes(keys)),
        Op::SetDao { program, collection, backers, voting_epochs, quorum_bps } => t("SetDao")
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("backers", uint(*backers as u64))
            .field("votingEpochs", uint(*voting_epochs))
            .field("quorumBps", uint(*quorum_bps as u64)),
        Op::DaoClock { program, height, hash } => t("DaoClock")
            .field("program", p(program))
            .field("height", uint(*height as u64))
            .field("hash", b32(hash)),
        Op::SetDaoTerms { program, collection, backers, window_blocks, quorum_bps } => t("SetDaoTerms")
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("backers", uint(*backers as u64))
            .field("windowBlocks", uint(*window_blocks))
            .field("quorumBps", uint(*quorum_bps as u64)),
        Op::MemberPass { holder, program, collection, item, pass } => t("MemberPass")
            .field("holder", b32(holder))
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("item", b32(item))
            .field("pass", b32(pass)),
        Op::Propose { proposer, program, collection, item, text, pay } => t("Propose")
            .field("proposer", b32(proposer))
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("item", b32(item))
            .field("text", b32(text))
            .field("pay", payment(pay)),
        Op::Vote { voter, program, collection, proposal, items, choice } => t("Vote")
            .field("voter", b32(voter))
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("proposal", uint(*proposal as u64))
            .field("choice", uint(*choice as u64))
            .field("items", hashes(items)),
        Op::SetZynTrack { program, collection, team, rule, share_bps } => t("SetZynTrack")
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("team", b32(team))
            .field("rule", uint(*rule as u64))
            .field("shareBps", uint(*share_bps as u64)),
        Op::ProposeZyn { proposer, program, collection, item, text } => t("ProposeZyn")
            .field("proposer", b32(proposer))
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("item", b32(item))
            .field("text", b32(text)),
        Op::TeamVote { team, program, collection, proposal, choice } => t("TeamVote")
            .field("team", b32(team))
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("proposal", uint(*proposal as u64))
            .field("choice", uint(*choice as u64)),
        Op::SetCurveQuote { program, quote, graduation_mc, bond } => t("SetCurveQuote")
            .field("program", p(program))
            .field("graduationMc", amount(quote, *graduation_mc))
            .field("bond", amount(quote, *bond)),
        Op::SetSale { program, collection, ticket_price, claim_price, open_price, treasury_bps } => t("SetSale")
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("ticketPrice", units(*ticket_price))
            .field("claimPrice", units(*claim_price))
            .field("openPrice", units(*open_price))
            .field("treasuryBps", uint(*treasury_bps as u64)),
        Op::BuyTickets { buyer, program, collection, count, nonce, inputs: i, change } => t("BuyTickets")
            .field("buyer", b32(buyer))
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("count", uint(*count as u64))
            .field("nonce", b32(nonce))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::CloseSale { program, collection, zcash_height, zcash_hash } => t("CloseSale")
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("zcashHeight", uint(*zcash_height as u64))
            .field("zcashHash", b32(zcash_hash)),
        Op::PostDraw { program, collection, root } => t("PostDraw")
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("root", b32(root)),
        Op::ClaimItems { buyer, program, collection, nonce, k, serials: s, proof: pf, items, inputs: i, change } => t("ClaimItems")
            .field("buyer", b32(buyer))
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("nonce", b32(nonce))
            .field("k", uint(*k as u64))
            .field("serials", serials(s))
            .field("proof", proof(pf))
            .field("items", notes(items))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::PostOpenMint { program, collection, root, count } => t("PostOpenMint")
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("root", b32(root))
            .field("count", uint(*count as u64)),
        Op::SetOpenTerms { program, collection, listed_price, cap, unbacked_credit } => t("SetOpenTerms")
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("listedPrice", units(*listed_price))
            .field("cap", uint(*cap as u64))
            .field("unbackedCredit", Value::Bool(*unbacked_credit)),
        Op::MintOpen { buyer, program, collection, serial, proof: pf, item, nonce, inputs: i, change } => t("MintOpen")
            .field("buyer", b32(buyer))
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("serial", uint(*serial as u64))
            .field("proof", proof(pf))
            .field("item", note(item))
            .field("nonce", b32(nonce))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::SetVoucherCap { program, collection, cap } => t("SetVoucherCap")
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("cap", uint(*cap as u64)),
        Op::FundSaleCredit { funder, program, collection, amount: v, nonce, inputs: i, change } => t("FundSaleCredit")
            .field("funder", b32(funder))
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("amount", units(*v))
            .field("nonce", b32(nonce))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::PostCredit { program, collection, burn, commitment, amount: v } => t("PostCredit")
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("burn", b32(burn))
            .field("commitment", b32(commitment))
            .field("amount", units(*v)),
        Op::RedeemCredit { buyer, program, collection, secret } => t("RedeemCredit")
            .field("buyer", b32(buyer))
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("secret", b32(secret)),
        Op::PostVoucher { program, collection, burn, commitment, count } => t("PostVoucher")
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("burn", b32(burn))
            .field("commitment", b32(commitment))
            .field("count", uint(*count as u64)),
        Op::ClaimVoucherItems { buyer, program, collection, secret, k, serials: s, proof: pf, items, inputs: i, change } => t("ClaimVoucherItems")
            .field("buyer", b32(buyer))
            .field("program", p(program))
            .field("collection", b32(collection))
            .field("secret", b32(secret))
            .field("k", uint(*k as u64))
            .field("serials", serials(s))
            .field("proof", proof(pf))
            .field("items", notes(items))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::RegisterBridged { program, network, origin, decimals } => t("RegisterBridged")
            .field("program", p(program))
            .field("network", Value::Bytes(network.clone()))
            .field("origin", Value::Bytes(origin.clone()))
            .field("decimals", uint(*decimals as u64)),
        Op::DepositCommitted { program, asset, gross, external_ref, commitment } => t("DepositCommitted")
            .field("program", p(program))
            .field("gross", amount(asset, *gross))
            .field("externalRef", b32(external_ref))
            .field("commitment", b32(commitment)),
        Op::ClaimDeposit { owner, program, secret, asset, output } => t("ClaimDeposit")
            .field("owner", b32(owner))
            .field("program", p(program))
            .field("secret", b32(secret))
            .field("asset", b32(asset))
            .field("output", note(output)),
        Op::LendList { program, asset, max_ltv_bps, liquidation_bps, penalty_bps } => t("LendList")
            .field("program", p(program))
            .field("asset", b32(asset))
            .field("maxLtvBps", uint(*max_ltv_bps as u64))
            .field("liquidationBps", uint(*liquidation_bps as u64))
            .field("penaltyBps", uint(*penalty_bps as u64)),
        Op::LendPrices { program, at, prices: ps } => t("LendPrices")
            .field("program", p(program))
            .field("at", uint(*at))
            .field("prices", prices(ps)),
        Op::LendSupply { lender, program, asset, amount: v, nonce, inputs: i, change } => t("LendSupply")
            .field("lender", b32(lender))
            .field("program", p(program))
            .field("amount", amount(asset, *v))
            .field("nonce", b32(nonce))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::LendWithdraw { lender, program, asset, shares, nonce, inputs: i, change } => t("LendWithdraw")
            .field("lender", b32(lender))
            .field("program", p(program))
            .field("asset", b32(asset))
            .field("shares", units(*shares))
            .field("nonce", b32(nonce))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::LendOpen { borrower, program, collateral_asset, collateral, borrow_asset, amount: v, nonce, inputs: i, change } => t("LendOpen")
            .field("borrower", b32(borrower))
            .field("program", p(program))
            .field("collateral", amount(collateral_asset, *collateral))
            .field("amount", amount(borrow_asset, *v))
            .field("nonce", b32(nonce))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::LendRepay { borrower, program, position, amount: v, nonce, inputs: i, change } => t("LendRepay")
            .field("borrower", b32(borrower))
            .field("program", p(program))
            .field("position", b32(position))
            .field("amount", units(*v))
            .field("nonce", b32(nonce))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::LendAddCollateral { borrower, program, position, amount: v, inputs: i, change } => t("LendAddCollateral")
            .field("borrower", b32(borrower))
            .field("program", p(program))
            .field("position", b32(position))
            .field("amount", units(*v))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::LendRemoveCollateral { borrower, program, position, amount: v, nonce } => t("LendRemoveCollateral")
            .field("borrower", b32(borrower))
            .field("program", p(program))
            .field("position", b32(position))
            .field("amount", units(*v))
            .field("nonce", b32(nonce)),
        Op::LendLimits { program, asset, collateral_cap, borrow_cap, min_borrow_usd } => t("LendLimits")
            .field("program", p(program))
            .field("collateralCap", amount(asset, *collateral_cap))
            .field("borrowCap", amount(asset, *borrow_cap))
            .field("minBorrowUsd", units(*min_borrow_usd)),
        Op::LendBid { bidder, program, lot, pay, nonce, inputs: i, change } => t("LendBid")
            .field("bidder", b32(bidder))
            .field("program", p(program))
            .field("lot", b32(lot))
            .field("pay", units(*pay))
            .field("nonce", b32(nonce))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::LendRules { program, version } => t("LendRules")
            .field("program", p(program))
            .field("version", uint(*version as u64)),
        Op::LendTime { program, at } => t("LendTime")
            .field("program", p(program))
            .field("at", uint(*at)),
        Op::PayCreate { payer, program, payee, asset, amount: v, every, first_due, periods, fund_periods, reference, nonce, inputs: i, change } => {
            let (unit, count) = every_parts(*every);
            t("PayCreate")
                .field("payer", b32(payer))
                .field("program", p(program))
                .field("payee", b32(payee))
                .field("amountPerPeriod", amount(asset, *v))
                .field("everyUnit", Value::String(unit.to_string()))
                .field("everyCount", uint(count as u64))
                .field("firstDue", uint(*first_due))
                // 0 with `periodsSet` false: until cancelled.
                .field("periods", uint(periods.unwrap_or(0) as u64))
                .field("periodsSet", Value::Bool(periods.is_some()))
                .field("fundPeriods", uint(*fund_periods as u64))
                .field("reference", b32(reference))
                .field("nonce", b32(nonce))
                .field("inputs", inputs(i))
                .field("change", notes(change))
        }
        Op::PayTopUp { payer, program, schedule, periods, inputs: i, change } => t("PayTopUp")
            .field("payer", b32(payer))
            .field("program", p(program))
            .field("schedule", b32(schedule))
            .field("addPeriods", uint(*periods as u64))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::PayCancel { payer, program, schedule } => t("PayCancel")
            .field("payer", b32(payer))
            .field("program", p(program))
            .field("schedule", b32(schedule)),
        Op::PayOnce { payer, program, payee, asset, amount: v, reference, nonce, inputs: i, change } => t("PayOnce")
            .field("payer", b32(payer))
            .field("program", p(program))
            .field("payee", b32(payee))
            .field("amount", amount(asset, *v))
            .field("reference", b32(reference))
            .field("nonce", b32(nonce))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        // The asset is the payment's, which the ledger looks up.
        Op::PayRefund { payee, program, payment, amount: v, inputs: i, change } => t("PayRefund")
            .field("payee", b32(payee))
            .field("program", p(program))
            .field("payment", b32(payment))
            .field("amount", units(*v))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::PayClock { program, at } => t("PayClock")
            .field("program", p(program))
            .field("at", uint(*at)),
        Op::PayFund { program, terms, gross, external_ref } => {
            let (unit, count) = every_parts(terms.every);
            t("PayFund")
                .field("program", p(program))
                .field("payer", b32(&terms.payer))
                .field("amountPerPeriod", amount(&terms.asset, terms.amount))
                .field("everyUnit", Value::String(unit.to_string()))
                .field("everyCount", uint(count as u64))
                .field("firstDue", uint(terms.first_due))
                // 0 means until stopped (`periods: None`).
                .field("periods", uint(terms.periods.unwrap_or(0) as u64))
                .field("periodsSet", Value::Bool(terms.periods.is_some()))
                .field("reference", b32(&terms.reference))
                .field("nonce", b32(&terms.nonce))
                .field("payout", b32(&terms.ext.payout))
                .field("refund", b32(&terms.ext.refund))
                .field("stoppableByPayer", Value::Bool(terms.ext.stop == crate::pay::Stop::Payer))
                .field("public", Value::Bool(terms.ext.public))
                .field("gross", amount(&terms.asset, *gross))
                .field("externalRef", b32(external_ref))
        }
        Op::LendInsure { donor, program, asset, amount: v, inputs: i, change } => t("LendInsure")
            .field("donor", b32(donor))
            .field("program", p(program))
            .field("amount", amount(asset, *v))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::WitnessBond { operator, program, keys, threshold, asset, amount: v, until_epoch, inputs: i, change } => t("WitnessBond")
            .field("operator", b32(operator))
            .field("program", p(program))
            .field("threshold", uint(*threshold as u64))
            .field("keys", hashes(keys))
            .field("amount", amount(asset, *v))
            .field("untilEpoch", uint(*until_epoch))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::ReleaseBond { operator, program, witness, payout } => t("ReleaseBond")
            .field("operator", b32(operator))
            .field("program", p(program))
            .field("witness", b32(witness))
            .field("payout", note(payout)),
        Op::CloseBond { closer, program, witness } => t("CloseBond").field("closer", b32(closer)).field("program", p(program)).field("witness", b32(witness)),
        Op::SetProgramTerms { program, fee_asset, byte_price, cycle_price, max_cycles } => t("SetProgramTerms")
            .field("program", p(program))
            .field("bytePrice", amount(fee_asset, *byte_price))
            .field("cyclePrice", amount(fee_asset, *cycle_price))
            .field("maxCycles", uint(*max_cycles)),
        Op::Deploy { deployer, program, code_hash, code, salt, admin, allowance, init, nonce, max_cycles, inputs: i, change } => t("Deploy")
            .field("deployer", b32(deployer))
            .field("program", p(program))
            .field("codeHash", b32(code_hash))
            .field("code", Value::Bytes(code.clone()))
            .field("salt", b32(salt))
            .field("admin", opt(admin))
            .field("allowance", uint(*allowance))
            .field("init", Value::Bytes(init.clone()))
            .field("nonce", b32(nonce))
            .field("maxCycles", uint(*max_cycles))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::Call { caller, program, target, input, attach, nonce, max_cycles, inputs: i, change } => t("Call")
            .field("caller", b32(caller))
            .field("program", p(program))
            .field("target", b32(target))
            .field("input", Value::Bytes(input.clone()))
            .field("attach", list(attach, (Z, Fixed::ZERO), |(a, v)| amount_struct(a, *v)))
            .field("nonce", b32(nonce))
            .field("maxCycles", uint(*max_cycles))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::FundProgram { funder, program, target, bytes, inputs: i, change } => t("FundProgram")
            .field("funder", b32(funder))
            .field("program", p(program))
            .field("target", b32(target))
            .field("bytes", uint(*bytes))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::Upgrade { admin, program, target, code_hash, code, new_admin, inputs: i, change } => t("Upgrade")
            .field("admin", b32(admin))
            .field("program", p(program))
            .field("target", b32(target))
            .field("codeHash", b32(code_hash))
            .field("code", Value::Bytes(code.clone()))
            .field("newAdmin", opt(new_admin))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::UploadCode { uploader, program, code, inputs: i, change } => t("UploadCode")
            .field("uploader", b32(uploader))
            .field("program", p(program))
            .field("code", Value::Bytes(code.clone()))
            .field("inputs", inputs(i))
            .field("change", notes(change)),
        Op::Lock { owner, program, witness, expires_at_epoch, notes: n } => t("Lock")
            .field("owner", b32(owner))
            .field("program", p(program))
            .field("witness", b32(witness))
            .field("expiresAtEpoch", uint(*expires_at_epoch))
            .field("notes", inputs(n)),
        Op::Unlock { owner, program, notes: n } => t("Unlock")
            .field("owner", b32(owner))
            .field("program", p(program))
            .field("notes", hashes(n)),
        Op::WitnessedSpend { program, body, cert: c } => t("WitnessedSpend")
            .field("spender", b32(&body.spender))
            .field("program", p(program))
            .field("witness", b32(&body.witness))
            .field("inputs", inputs(&body.inputs))
            .field("outputs", locked(&body.outputs))
            .field("cert", cert(c)),
        Op::ClaimEquivocation { claimant, program, body, cert: c, payout, deposit_inputs, deposit_change } => t("ClaimEquivocation")
            .field("claimant", b32(claimant))
            .field("program", p(program))
            .field("spender", b32(&body.spender))
            .field("witness", b32(&body.witness))
            .field("inputs", inputs(&body.inputs))
            .field("outputs", locked(&body.outputs))
            .field("cert", cert(c))
            .field("payout", note(payout))
            .field("depositInputs", inputs(deposit_inputs))
            .field("depositChange", notes(deposit_change)),
        Op::Seal => t("Seal"),
    }
}

/// What an EVM wallet's prompt for `op` cannot show its signer (C-9, SPEC
/// S13), and what the app that hands it the frame must vouch for instead.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Unshown {
    /// A withdrawal's destination commitment: the prompt shows it, never the
    /// address it commits to.
    ExitDestination(Hash),
    /// The commitment of a note created for the signer: its nonce and sealed
    /// copy decide whether the signer's wallet ever finds it, and the prompt
    /// shows neither.
    OwnOutput(Hash),
}

/// Everything about `op` that an EVM prompt cannot show `signer`: every
/// withdrawal destination, and every note it creates for `signer`.
pub fn evm_unshown(op: &Op, signer: &zyn_vm::spec::AccountId) -> Vec<Unshown> {
    let mut out = Vec::new();
    if let Op::Withdraw { destination, .. } = op {
        out.push(Unshown::ExitDestination(*destination));
    }
    for o in op.created() {
        if &o.note.owner == signer {
            if let Ok(c) = zyn_vm::object::commitment(&o.note) {
                out.push(Unshown::OwnOutput(c));
            }
        }
    }
    out
}

/// Whether the app may hand `op` to an EVM wallet for `signer`: every
/// destination is one it computed itself from an address the holder gave
/// (`destinations`), and every note for the signer is one it built and whose
/// sealed copy it opened with the signer's viewing key (`opened`, by
/// commitment). The first thing not vouched for, otherwise.
pub fn evm_prompt_vouched(op: &Op, signer: &zyn_vm::spec::AccountId, destinations: &[Hash], opened: &[Hash]) -> Result<(), Unshown> {
    for u in evm_unshown(op, signer) {
        let ok = match u {
            Unshown::ExitDestination(d) => destinations.contains(&d),
            Unshown::OwnOutput(c) => opened.contains(&c),
        };
        if !ok {
            return Err(u);
        }
    }
    Ok(())
}
