//! `receipts_json` version 1 held to the Rust enum, and the SDK held to both.
//!
//! One receipt of every `objectvm::Receipt` variant (read from the source, so
//! a new variant without a sample fails here), each written twice into
//! `packages/zyn-sdk/test/fixtures/receipts-v1.json`: as the deprecated
//! `Debug` text and as version 1. The SDK parses both and must get the same
//! receipt. `ZYN_SDK_REGEN=1` rewrites the file; otherwise drift fails.

use objectvm::Receipt;
use serde_json::{json, Value};
use zynzapd::object_receipts::{kind, receipt_json, receipts_json, result_body, VERSION};
use zyn_vm::{Checkpoint, Fixed};

fn h(n: u8) -> [u8; 32] {
    let mut x = [n; 32];
    x[31] = 0xF0 | (n & 0x0F);
    x
}

fn f(n: i128) -> Fixed {
    Fixed(n * 1_000_000_000_000_000_000 + 250_000_000_000_000_000)
}

fn every() -> Vec<Receipt> {
    use Receipt::*;
    vec![
        Minted { commitment: h(1), position: 7 },
        Spent { spent: vec![h(1), h(2)], created: vec![h(3)] },
        Deposited { commitment: h(1), position: 8 },
        Withdrawing { amount: f(2), destination: h(4) },
        Registered { account: h(5) },
        Settled { index: 3, txid: h(6) },
        Listed { item: h(7) },
        Delisted { item: h(7) },
        Taken { item: h(7), created: vec![h(8), h(9)] },
        Pooled { pool: h(10), shares: f(3), source: h(11) },
        Unpooled { pool: h(10), source: h(11) },
        Ordered { order: h(12) },
        Claimed { created: vec![] },
        Launched { token: h(13) },
        Committed { commit: h(14) },
        FeesSet { bridge_bps: 50 },
        CollectionRegistered { asset: h(15) },
        Redeemed { paid: f(1), source: h(16) },
        CurveCreated { token: h(17) },
        CurveTermsSet { fee_bps: 100, bond: f(4) },
        CurveQuoteSet { quote: h(18), unit: 100_000_000, bond: f(5) },
        SaleGated { collection: h(19), base: 2 },
        DaoSet { collection: h(19) },
        DaoClock { height: 3_100_000 },
        PassSet { collection: h(19) },
        Proposed { collection: h(19), id: 4 },
        Voted { collection: h(19), id: 4, items: 3 },
        ZynTrackSet { collection: h(19) },
        TeamVoted { collection: h(19), id: 4, choice: 1 },
        BuyersAllowed { collection: h(19), added: 12 },
        SaleOpened { collection: h(19) },
        TicketsBought { first: h(20), count: 5 },
        SaleClosed { collection: h(19), tickets: 400 },
        DrawPosted { collection: h(19) },
        ItemsClaimed { created: vec![h(21)] },
        OpenMintPosted { collection: h(19), count: 4000 },
        OpenTermsSet { collection: h(19), listed_price: f(0), cap: 20, unbacked_credit: true },
        VoucherCapSet { collection: h(19), cap: 100 },
        VoucherPosted { first: h(22), count: 2 },
        SaleCreditFunded { collection: h(19), budget: f(6) },
        CreditPosted { key: h(23), amount: f(7) },
        CreditRedeemed { amount: f(7) },
        BridgedRegistered { asset: h(24) },
        DepositWaiting { key: h(25), amount: f(8) },
        Lent { id: h(26) },
        WitnessBonded { witness: h(27), bond: f(9) },
        BondReleased { witness: h(27) },
        Locked { witness: h(27), notes: 2 },
        Unlocked { notes: 2 },
        WitnessSpent { spent: vec![h(28)], created: vec![h(29), h(30)] },
        EquivocationClaimed { witness: h(27), claimed: f(10) },
        EquivocationPaid { witness: h(27), paid: Fixed(-1) },
        BondBurned { witness: h(27), burned: f(11) },
        ProgramTermsSet { fee_asset: h(28), byte_price: f(12), cycle_price: f(13), max_cycles: 20_000_000 },
        Deployed { program: h(29), code: h(30) },
        Called { program: h(29), cycles: 4321, output: vec![1, 2, 3], claims: vec![h(31)] },
        ProgramEvent { program: h(29), topic: h(32), data: vec![9; 40] },
        ProgramFailed { program: h(29), code: 7, message: b"no".to_vec() },
        CallFailed { program: h(29), code: 3, message: b"stop".to_vec() },
        ProgramCharged { cycles: 9_000, fee: f(14), refunds: vec![h(35), h(36)] },
        ProgramFunded { program: h(29), allowance: 65_536 },
        ProgramUpgraded { program: h(29), code: h(33), admin: Some(h(34)) },
        CodeUploaded { code: h(30) },
        Paid { id: h(31) },
        Refused("a note may be spent once, and \"this\" one was"),
        Sealed(Checkpoint {
            chain_id: 212,
            epoch: 41_000,
            parent_root: h(31),
            state_root: h(32),
            intent_root: h(33),
            seq: 900_001,
            intents: 12,
            gross_volume: f(10),
        }),
    ]
}

/// The variant names of `pub enum Receipt`, from the source.
fn variants_in_source() -> Vec<String> {
    let src = include_str!("../../objectvm/src/lib.rs");
    let start = src.find("pub enum Receipt {").expect("enum Receipt");
    let end = start + src[start..].find("\n}\n").expect("end of enum Receipt");
    src[start..end]
        .lines()
        .skip(1)
        .filter_map(|l| {
            let t = l.strip_prefix("    ")?;
            if t.starts_with(' ') || t.starts_with('/') {
                return None;
            }
            let name: String = t.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
            (!name.is_empty()).then_some(name)
        })
        .collect()
}

#[test]
fn every_receipt_variant_has_a_version_1_form() {
    let mut src = variants_in_source();
    let mut ours: Vec<String> = every().iter().map(|r| kind(r).to_string()).collect();
    src.sort();
    ours.sort();
    assert_eq!(src, ours);
    for r in every() {
        let j = receipt_json(&r);
        assert_eq!(j["type"], kind(&r));
        // The type is the Debug name: the deprecated text starts with it.
        assert!(format!("{r:?}").starts_with(kind(&r)), "{r:?}");
    }
}

#[test]
fn version_1_is_what_it_says() {
    let all = receipts_json(&every());
    assert_eq!(all["version"], VERSION);
    let items = all["items"].as_array().unwrap();
    let spent = &items[1];
    assert_eq!(spent, &json!({ "type": "Spent", "spent": [hex(&h(1)), hex(&h(2))], "created": [hex(&h(3))] }));
    // An amount is its raw integer as a decimal string; a negative one keeps its sign.
    assert_eq!(items[3]["amount"], "2250000000000000000");
    assert_eq!(items.iter().find(|i| i["type"] == "EquivocationPaid").unwrap()["paid"], "-1");
    let sealed = items.iter().find(|i| i["type"] == "Sealed").unwrap();
    assert_eq!(sealed["checkpoint"]["epoch"], 41_000);
    assert_eq!(sealed["checkpoint"]["gross_volume"], "10250000000000000000");
    // The node's answer keeps the old text as it was and adds the new form.
    let rs = vec![Receipt::Registered { account: h(5) }];
    let v: Value = serde_json::from_str(&result_body(&rs)).unwrap();
    assert_eq!(v["result"]["receipts"], format!("{rs:?}"));
    assert_eq!(v["result"]["receipts_json"], receipts_json(&rs));
    assert_eq!(v["id"], 1);
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[test]
fn the_receipt_vectors_are_what_the_sdk_is_held_to() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../packages/zyn-sdk/test/fixtures/receipts-v1.json");
    let cases: Vec<Value> = every()
        .iter()
        .map(|r| json!({ "type": kind(r), "debug": format!("{:?}", vec![r.clone()]), "json": receipt_json(r) }))
        .collect();
    let now = serde_json::to_string_pretty(&json!({ "version": VERSION, "receipts": cases })).unwrap() + "\n";
    if std::env::var("ZYN_SDK_REGEN").as_deref() == Ok("1") || !path.exists() {
        std::fs::write(&path, &now).unwrap();
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), now, "receipts-v1.json drifted from Rust; if intended, ZYN_SDK_REGEN=1 and update the SDK");
}
