//! The object ledger's receipts as JSON: `receipts_json` in the node's answer.
//!
//! The node has always answered a transition with `receipts`, the Rust `Debug`
//! text of `Vec<objectvm::Receipt>`. That stays, unchanged, for every client
//! that reads it, and is deprecated: new clients read `receipts_json`.
//!
//! ```json
//! "receipts_json": { "version": 1, "items": [ { "type": "Spent", "spent": ["…"], "created": ["…"] } ] }
//! ```
//!
//! Version 1, and what never changes within it:
//! - each item's `type` is the `Receipt` variant's name;
//! - its other keys are the variant's Rust field names, as written (snake case);
//!   `Refused` carries `reason`, `Sealed` carries `checkpoint`, whose keys are
//!   `Checkpoint`'s field names;
//! - a hash, account or asset is 64 lowercase hex characters;
//! - an amount (`Fixed`) is its raw 18-decimal integer as a decimal string
//!   (`"1500000000000000000"` is 1.5), as is any other 128-bit integer;
//! - a count, index, epoch or height is a JSON number;
//! - a list is a JSON array.
//!
//! A new receipt variant adds a `type`; renaming a field or changing a
//! representation is version 2, a new key beside this one. The match below has
//! no wildcard, so a variant added to objectvm does not compile until it has a
//! form here, and `tests/receipts_json.rs` holds the SDK to it.

use objectvm::Receipt;
use serde_json::{json, Map, Value};
use zyn_vm::{Checkpoint, Fixed};

/// The version of the form [`receipts_json`] writes.
pub const VERSION: u32 = 1;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn h(b: &[u8; 32]) -> Value {
    json!(hex(b))
}

fn hs(v: &[[u8; 32]]) -> Value {
    Value::Array(v.iter().map(h).collect())
}

fn f(v: Fixed) -> Value {
    json!(v.0.to_string())
}

fn checkpoint(cp: &Checkpoint) -> Value {
    json!({
        "chain_id": cp.chain_id,
        "epoch": cp.epoch,
        "parent_root": h(&cp.parent_root),
        "state_root": h(&cp.state_root),
        "intent_root": h(&cp.intent_root),
        "seq": cp.seq,
        "intents": cp.intents,
        "gross_volume": f(cp.gross_volume),
    })
}

/// The variant's name: the item's `type`.
pub fn kind(r: &Receipt) -> &'static str {
    item(r).0
}

fn item(r: &Receipt) -> (&'static str, Value) {
    use Receipt::*;
    match r {
        Minted { commitment, position } => ("Minted", json!({ "commitment": h(commitment), "position": position })),
        Spent { spent, created } => ("Spent", json!({ "spent": hs(spent), "created": hs(created) })),
        Deposited { commitment, position } => ("Deposited", json!({ "commitment": h(commitment), "position": position })),
        Withdrawing { amount, destination } => ("Withdrawing", json!({ "amount": f(*amount), "destination": h(destination) })),
        Registered { account } => ("Registered", json!({ "account": h(account) })),
        Settled { index, txid } => ("Settled", json!({ "index": index, "txid": h(txid) })),
        Listed { item } => ("Listed", json!({ "item": h(item) })),
        Delisted { item } => ("Delisted", json!({ "item": h(item) })),
        Taken { item, created } => ("Taken", json!({ "item": h(item), "created": hs(created) })),
        Pooled { pool, shares, source } => ("Pooled", json!({ "pool": h(pool), "shares": f(*shares), "source": h(source) })),
        Unpooled { pool, source } => ("Unpooled", json!({ "pool": h(pool), "source": h(source) })),
        Ordered { order } => ("Ordered", json!({ "order": h(order) })),
        Claimed { created } => ("Claimed", json!({ "created": hs(created) })),
        Launched { token } => ("Launched", json!({ "token": h(token) })),
        Committed { commit } => ("Committed", json!({ "commit": h(commit) })),
        FeesSet { bridge_bps } => ("FeesSet", json!({ "bridge_bps": bridge_bps })),
        CollectionRegistered { asset } => ("CollectionRegistered", json!({ "asset": h(asset) })),
        Redeemed { paid, source } => ("Redeemed", json!({ "paid": f(*paid), "source": h(source) })),
        CurveCreated { token } => ("CurveCreated", json!({ "token": h(token) })),
        CurveTermsSet { fee_bps, bond } => ("CurveTermsSet", json!({ "fee_bps": fee_bps, "bond": f(*bond) })),
        CurveQuoteSet { quote, unit, bond } => ("CurveQuoteSet", json!({ "quote": h(quote), "unit": unit.to_string(), "bond": f(*bond) })),
        SaleGated { collection, base } => ("SaleGated", json!({ "collection": h(collection), "base": base })),
        DaoSet { collection } => ("DaoSet", json!({ "collection": h(collection) })),
        DaoClock { height } => ("DaoClock", json!({ "height": height })),
        PassSet { collection } => ("PassSet", json!({ "collection": h(collection) })),
        Proposed { collection, id } => ("Proposed", json!({ "collection": h(collection), "id": id })),
        Voted { collection, id, items } => ("Voted", json!({ "collection": h(collection), "id": id, "items": items })),
        ZynTrackSet { collection } => ("ZynTrackSet", json!({ "collection": h(collection) })),
        TeamVoted { collection, id, choice } => ("TeamVoted", json!({ "collection": h(collection), "id": id, "choice": choice })),
        BuyersAllowed { collection, added } => ("BuyersAllowed", json!({ "collection": h(collection), "added": added })),
        SaleOpened { collection } => ("SaleOpened", json!({ "collection": h(collection) })),
        TicketsBought { first, count } => ("TicketsBought", json!({ "first": h(first), "count": count })),
        SaleClosed { collection, tickets } => ("SaleClosed", json!({ "collection": h(collection), "tickets": tickets })),
        DrawPosted { collection } => ("DrawPosted", json!({ "collection": h(collection) })),
        ItemsClaimed { created } => ("ItemsClaimed", json!({ "created": hs(created) })),
        OpenMintPosted { collection, count } => ("OpenMintPosted", json!({ "collection": h(collection), "count": count })),
        OpenTermsSet { collection, listed_price, cap, unbacked_credit } => (
            "OpenTermsSet",
            json!({ "collection": h(collection), "listed_price": f(*listed_price), "cap": cap, "unbacked_credit": unbacked_credit }),
        ),
        VoucherCapSet { collection, cap } => ("VoucherCapSet", json!({ "collection": h(collection), "cap": cap })),
        VoucherPosted { first, count } => ("VoucherPosted", json!({ "first": h(first), "count": count })),
        SaleCreditFunded { collection, budget } => ("SaleCreditFunded", json!({ "collection": h(collection), "budget": f(*budget) })),
        CreditPosted { key, amount } => ("CreditPosted", json!({ "key": h(key), "amount": f(*amount) })),
        CreditRedeemed { amount } => ("CreditRedeemed", json!({ "amount": f(*amount) })),
        BridgedRegistered { asset } => ("BridgedRegistered", json!({ "asset": h(asset) })),
        DepositWaiting { key, amount } => ("DepositWaiting", json!({ "key": h(key), "amount": f(*amount) })),
        Lent { id } => ("Lent", json!({ "id": h(id) })),
        Paid { id } => ("Paid", json!({ "id": h(id) })),
        WitnessBonded { witness, bond } => ("WitnessBonded", json!({ "witness": h(witness), "bond": f(*bond) })),
        BondReleased { witness } => ("BondReleased", json!({ "witness": h(witness) })),
        Locked { witness, notes } => ("Locked", json!({ "witness": h(witness), "notes": notes })),
        Unlocked { notes } => ("Unlocked", json!({ "notes": notes })),
        WitnessSpent { spent, created } => ("WitnessSpent", json!({ "spent": hs(spent), "created": hs(created) })),
        EquivocationClaimed { witness, claimed } => ("EquivocationClaimed", json!({ "witness": h(witness), "claimed": f(*claimed) })),
        EquivocationPaid { witness, paid } => ("EquivocationPaid", json!({ "witness": h(witness), "paid": f(*paid) })),
        BondBurned { witness, burned } => ("BondBurned", json!({ "witness": h(witness), "burned": f(*burned) })),
        ProgramTermsSet { fee_asset, byte_price, cycle_price, max_cycles } => (
            "ProgramTermsSet",
            json!({ "fee_asset": h(fee_asset), "byte_price": f(*byte_price), "cycle_price": f(*cycle_price), "max_cycles": max_cycles }),
        ),
        Deployed { program, code } => ("Deployed", json!({ "program": h(program), "code": h(code) })),
        Called { program, cycles, output, claims } => ("Called", json!({ "program": h(program), "cycles": cycles, "output": hex(output), "claims": hs(claims) })),
        ProgramEvent { program, topic, data } => ("ProgramEvent", json!({ "program": h(program), "topic": h(topic), "data": hex(data) })),
        ProgramFailed { program, code, message } => ("ProgramFailed", json!({ "program": h(program), "code": code, "message": hex(message) })),
        CallFailed { program, code, message } => ("CallFailed", json!({ "program": h(program), "code": code, "message": hex(message) })),
        ProgramCharged { cycles, fee, refunds } => ("ProgramCharged", json!({ "cycles": cycles, "fee": f(*fee), "refunds": hs(refunds) })),
        ProgramFunded { program, allowance } => ("ProgramFunded", json!({ "program": h(program), "allowance": allowance })),
        ProgramUpgraded { program, code, admin } => ("ProgramUpgraded", json!({ "program": h(program), "code": h(code), "admin": admin.as_ref().map(h) })),
        CodeUploaded { code } => ("CodeUploaded", json!({ "code": h(code) })),
        Refused(reason) => ("Refused", json!({ "reason": reason })),
        Sealed(cp) => ("Sealed", json!({ "checkpoint": checkpoint(cp) })),
    }
}

/// One receipt in version 1.
pub fn receipt_json(r: &Receipt) -> Value {
    let (kind, fields) = item(r);
    let mut o = Map::new();
    o.insert("type".into(), json!(kind));
    if let Value::Object(m) = fields {
        o.extend(m);
    }
    Value::Object(o)
}

/// A transition's receipts in version 1: `{ "version": 1, "items": [...] }`.
pub fn receipts_json(rs: &[Receipt]) -> Value {
    json!({ "version": VERSION, "items": rs.iter().map(receipt_json).collect::<Vec<_>>() })
}

/// The node's answer to a transition: the deprecated `Debug` text, kept byte
/// for byte as before, and `receipts_json` beside it.
pub fn result_body(rs: &[Receipt]) -> String {
    let body = json!({
        "receipts": format!("{rs:?}"),
        "receipts_json": receipts_json(rs),
    });
    format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{body}}}")
}
