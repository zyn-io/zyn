//! The TypeScript SDK (`packages/zyn-sdk`) held to Rust.
//!
//! Two directions, both through committed files in `packages/zyn-sdk/test/fixtures`:
//!
//! * `ts-ops.json` is written by the SDK's tests: one intent per user-facing
//!   op, a distinct value in every field. Here every one must decode, re-encode
//!   to the same bytes, name the account `intent_authorities` demands, carry
//!   the field values the SDK says it wrote (read back from `Debug`), and run
//!   under the named program the VM expects: the VM refuses the same intent
//!   under another program as the wrong one.
//! * `rust-extra.json` is written here: the ops `object-vectors.json` does not
//!   carry, every named program id, a signed frame for a swap, and the
//!   opaque S13 digest EVM frames on 212 still sign, and the typed
//!   rendering's struct hash. The SDK's tests compare against it.
//!
//! `ZYN_SDK_REGEN=1 cargo test -p zynzapd --test sdk_vectors` rewrites
//! `rust-extra.json`; otherwise it is compared and a drift fails.

use ed25519_dalek::{Signer, SigningKey};
use objectvm::{Limits, ObjectVm, Op};
use serde_json::{json, Value};
use zyn_vm::eip712::Value as TypedValue;
use zyn_vm::read::Decoder;
use zyn_vm::spec::MicrochainVm;
use zyn_vm::{program, Fixed};

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap()).collect()
}

fn fixtures() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../packages/zyn-sdk/test/fixtures")
}

/// A field of the outermost struct as `Debug` prints it (`name: [32, 32, ...]`
/// or `name: 7.0`), found only at depth one so a note's own `nonce` inside a
/// change output is not mistaken for the intent's.
fn debug_field<'a>(dbg: &'a str, name: &str) -> Option<&'a str> {
    let key = format!("{name}: ");
    let bytes = dbg.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' | b'(' => depth += 1,
            b'}' | b']' | b')' => depth -= 1,
            _ => {}
        }
        if depth == 1 && dbg[i..].starts_with(&key) && matches!(bytes[i - 1], b' ' | b'{') {
            let rest = &dbg[i + key.len()..];
            let end = if rest.starts_with('[') {
                rest.find(']').map(|e| e + 1)
            } else {
                rest.find(|c| c == ',' || c == '}')
            }?;
            return Some(rest[..end].trim());
        }
        i += 1;
    }
    None
}

#[test]
fn every_intent_the_sdk_builds_decodes_reencodes_and_is_run_by_the_program_it_names() {
    let text = std::fs::read_to_string(fixtures().join("ts-ops.json")).expect("the SDK's tests write ts-ops.json");
    let cases: Vec<Value> = serde_json::from_str(&text).unwrap();
    assert!(cases.len() >= 38, "one per user-facing op");

    let mut seen_variants = std::collections::BTreeSet::new();
    let mut wrong_program_refused = 0;
    for c in &cases {
        let name = c["op"].as_str().unwrap();
        let bytes = unhex(c["hex"].as_str().unwrap());
        let mut d = Decoder::new(&bytes);
        let op = ObjectVm::decode_intent(&mut d).unwrap_or_else(|| panic!("{name}: Rust does not decode what the SDK encoded"));
        assert_eq!(d.remaining(), 0, "{name}: bytes left over after decoding");
        assert_eq!(ObjectVm::encode_intent(&op), bytes, "{name}: re-encoding differs");

        let dbg = format!("{op:?}");
        assert!(dbg.starts_with(&format!("{name} {{")) || dbg == *name, "{name}: decoded as {}", &dbg[..dbg.len().min(30)]);
        seen_variants.insert(name.to_string());

        // The account the VM demands a signature from is the one the SDK calls the actor.
        let want = c["hashes"][c["actor"].as_str().unwrap()].as_u64().unwrap() as u8;
        let auth = ObjectVm::intent_authorities(&op);
        assert_eq!(auth, vec![[want; 32]], "{name}: intent_authorities");

        // Field order and meaning: every field the SDK listed holds the value it wrote.
        for (field, byte) in c["hashes"].as_object().unwrap() {
            let got = debug_field(&dbg, field).unwrap_or_else(|| panic!("{name}: no field {field} in {dbg:.200}"));
            let first: u8 = got.trim_start_matches('[').split(',').next().unwrap().trim().parse().unwrap();
            assert_eq!(first, byte.as_u64().unwrap() as u8, "{name}.{field}");
        }
        for (field, text) in c["scalars"].as_object().unwrap() {
            let got = debug_field(&dbg, field).unwrap_or_else(|| panic!("{name}: no field {field}"));
            assert_eq!(got, text.as_str().unwrap(), "{name}.{field}");
        }

        // The program: right one is never refused as wrong, wrong one is refused as such.
        let program_hex = c["program"].as_str().unwrap();
        assert!(dbg.contains(&format!("ProgramId({:?})", unhex(program_hex))), "{name}: program field");
        // Programs are not on 212: their ops are checked on the devnet chain
        // that has them from genesis.
        let chain = if matches!(op, Op::Deploy { .. } | Op::Call { .. } | Op::FundProgram { .. } | Op::Upgrade { .. } | Op::UploadCode { .. }) { 7 } else { 212 };
        let mut vm = ObjectVm::genesis(chain, Limits { max_io: 8 });
        let refusal = |vm: &mut ObjectVm, op: &Op| format!("{:?}", vm.apply(1, op));
        let right = refusal(&mut vm, &op);
        for marker in ["wrong program", "unknown program", "implements only"] {
            assert!(!right.contains(marker), "{name}: the VM calls the SDK's program the wrong one: {right}");
        }
        let wrong_bytes = unhex(c["wrongProgramHex"].as_str().unwrap());
        let wrong = ObjectVm::decode_intent(&mut Decoder::new(&wrong_bytes)).unwrap();
        let mut vm2 = ObjectVm::genesis(chain, Limits { max_io: 8 });
        let w = refusal(&mut vm2, &wrong);
        if ["wrong program", "unknown program", "implements only"].iter().any(|m| w.contains(m)) {
            wrong_program_refused += 1;
        }
    }
    // The control: the check is real, so most wrong-program intents are refused for exactly that.
    assert!(wrong_program_refused >= cases.len() * 2 / 3, "only {wrong_program_refused} of {} wrong programs were refused as wrong", cases.len());
    assert_eq!(seen_variants.len(), cases.len());
}

fn extra() -> Value {
    const OWNER: [u8; 32] = [0xA1; 32];
    const TOKEN: [u8; 32] = [0xe0; 32];
    const ZEC: [u8; 32] = [0x0e; 32];
    let enc = |op: &Op| hex(&ObjectVm::encode_intent(op));

    let place_offer = Op::PlaceOffer {
        seller: OWNER,
        program: program::place_offer(),
        item: [0xC1; 32],
        price_asset: ZEC,
        price_amount: Fixed::whole(2),
        expires_at_epoch: 99_999,
    };
    let team_vote = Op::TeamVote { team: OWNER, program: program::dao(), collection: TOKEN, proposal: 7, choice: objectvm::dao::YES };
    let lend_insure = Op::LendInsure {
        donor: OWNER,
        program: program::lend_insure(),
        asset: ZEC,
        amount: Fixed::whole(3),
        inputs: vec![([0xC1; 32], [0xD1; 32]), ([0xC2; 32], [0xD2; 32])],
        change: vec![zynzapd::market_vectors::change()],
    };

    // Programs: one of each op, and every id the SDK derives.
    use objectvm::programs as pr;
    let code = vec![0x7f, b'E', b'L', b'F', 1, 2, 3];
    let ch = pr::code_hash(&code);
    let deploy = Op::Deploy {
        deployer: OWNER, program: pr::deploy_program(), code_hash: ch, code: code.clone(), salt: [0x5a; 32], admin: Some(OWNER),
        allowance: 4096, init: vec![1, 2], nonce: [0x6e; 32], max_cycles: 5_000_000, inputs: vec![([0xC1; 32], [0xD1; 32])],
        change: vec![zynzapd::market_vectors::change()],
    };
    let target = pr::program_address(&OWNER, &[0x5a; 32]);
    let call = Op::Call {
        caller: OWNER, program: pr::call_program(&ch), target, input: vec![0, 9, 9], attach: vec![(ZEC, Fixed::whole(2))],
        nonce: [0x6e; 32], max_cycles: 1_000_000, inputs: vec![([0xC1; 32], [0xD1; 32])], change: vec![zynzapd::market_vectors::change()],
    };
    let fund = Op::FundProgram { funder: OWNER, program: pr::fund_program(), target, bytes: 8192, inputs: vec![], change: vec![] };
    let upgrade = Op::Upgrade { admin: OWNER, program: pr::admin_program(), target, code_hash: ch, code: vec![], new_admin: None, inputs: vec![], change: vec![] };
    let upload = Op::UploadCode { uploader: OWNER, program: pr::deploy_program(), code: code.clone(), inputs: vec![], change: vec![] };
    let program_ops = json!({
        "code": hex(&code),
        "code_hash": hex(&ch),
        "call_program": hex(&pr::call_program(&ch).0),
        "program_address": hex(&target),
        "program_asset": hex(&pr::program_asset(&target, &ZEC)),
        "call_source": hex(&pr::call_source(&OWNER, &[0x6e; 32])),
        "refund_source": hex(&pr::refund_source(&OWNER, &[0x6e; 32])),
        "pay_id": hex(&pr::pay_id(&target, &OWNER, &[0x77; 32])),
        "rules": { "program-deploy": hex(&pr::deploy_program().0), "program-fund": hex(&pr::fund_program().0), "program-admin": hex(&pr::admin_program().0) },
        "deploy": enc(&deploy), "call": enc(&call), "fund": enc(&fund), "upgrade": enc(&upgrade), "upload": enc(&upload),
    });

    // Zyn Pay: one of each op a payer or payee signs.
    let ins = vec![([0xC1; 32], [0xD1; 32])];
    let pay_ops = json!({
        "create": enc(&Op::PayCreate {
            payer: OWNER, program: program::pay_create(), payee: [0x5E; 32], asset: ZEC, amount: Fixed::whole(2),
            every: objectvm::pay::Every::Months(1), first_due: 1_793_491_200, periods: Some(12), fund_periods: 3,
            reference: [0xEF; 32], nonce: [0x6e; 32], inputs: ins.clone(), change: vec![zynzapd::market_vectors::change()],
        }),
        "create_open": enc(&Op::PayCreate {
            payer: OWNER, program: program::pay_create(), payee: [0x5E; 32], asset: ZEC, amount: Fixed::whole(2),
            every: objectvm::pay::Every::Days(30), first_due: 1_793_491_200, periods: None, fund_periods: 1,
            reference: [0xEF; 32], nonce: [0x6e; 32], inputs: vec![], change: vec![],
        }),
        "top_up": enc(&Op::PayTopUp { payer: OWNER, program: program::pay_manage(), schedule: [0x5C; 32], periods: 4, inputs: ins.clone(), change: vec![] }),
        "cancel": enc(&Op::PayCancel { payer: OWNER, program: program::pay_manage(), schedule: [0x5C; 32] }),
        "once": enc(&Op::PayOnce {
            payer: OWNER, program: program::pay_once(), payee: [0x5E; 32], asset: ZEC, amount: Fixed::whole(5),
            reference: [0xEE; 32], nonce: [0x6f; 32], inputs: ins.clone(), change: vec![zynzapd::market_vectors::change()],
        }),
        "refund": enc(&Op::PayRefund { payee: OWNER, program: program::pay_refund(), payment: [0x77; 32], amount: Fixed::whole(1), inputs: ins, change: vec![] }),
    });

    // A signed swap, exactly as `zyn_submitSigned` takes it.
    let key = SigningKey::from_bytes(&[9u8; 32]);
    let account = zyn_vm::auth::account_of(zyn_vm::auth::Scheme::Ed25519, key.verifying_key().as_bytes());
    let pool = objectvm::market::pool_id(&ZEC, &TOKEN);
    let swap = Op::Swap {
        trader: account,
        program: program::amm_swap(),
        pool,
        sell_a: false,
        amount_in: Fixed::whole(5),
        min_out: Fixed(4_900_000_000_000_000_000),
        inputs: vec![([0xC1; 32], [0xD1; 32])],
        change: vec![zynzapd::market_vectors::change()],
        nonce: [0x6e; 32],
    };
    let auth = zyn_vm::auth::Authorization { chain_id: 212, vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(), valid_until_epoch: 4242 };
    let payload = zyn_vm::auth::signing_payload::<ObjectVm>(&auth, &swap);
    let sig = key.sign(&payload);
    let authorized = zyn_vm::verify::authorize_intent::<ObjectVm>(
        &[zyn_vm::verify::Credential::Ed25519 { key: key.verifying_key().to_bytes(), signature: sig.to_bytes() }],
        &auth,
        swap.clone(),
        &ObjectVm::genesis(212, Limits { max_io: 8 }),
    )
    .expect("a holder's own signature authorizes their own swap");

    // S13: the typed rendering's struct hash, and the opaque one EVM frames
    // on 212 still sign until `typed::typed_from`.
    let typed = ObjectVm::typed_intent(&swap).struct_hash();
    let opaque = objectvm::typed::opaque(&swap);
    let TypedValue::Bytes32(digest) = &opaque.fields[0].1 else { panic!("the opaque rendering is one bytes32") };

    let programs: Vec<(&str, [u8; 32])> = vec![
        ("private-transfer", program::private_transfer().0), ("amm-swap", program::amm_swap().0),
        ("add-liquidity", program::add_liquidity().0), ("remove-liquidity", program::remove_liquidity().0),
        ("withdraw", program::withdraw().0), ("settle-exit", program::settle_exit().0),
        ("register-viewing-key", program::register_viewing_key().0), ("deposit", program::deposit().0),
        ("place-offer", program::place_offer().0), ("cancel-offer", program::cancel_offer().0),
        ("take-offer", program::take_offer().0), ("claim", program::claim().0),
        ("launch-create", program::launch_create().0), ("launch-commit", program::launch_commit().0),
        ("configure-fees", program::configure_fees().0), ("register-collection", program::register_collection().0),
        ("mint-item", program::mint_item().0), ("redeem-item", program::redeem_item().0),
        ("sale-open", program::sale_open().0), ("dao-configure", program::dao_configure().0), ("dao", program::dao().0),
        ("sale-tickets", program::sale_tickets().0), ("sale-close", program::sale_close().0),
        ("sale-draw", program::sale_draw().0), ("sale-claim", program::sale_claim().0),
        ("sale-open-mint", program::sale_open_mint().0), ("sale-mint", program::sale_mint().0),
        ("sale-vouchers", program::sale_vouchers().0), ("bridge-register", program::bridge_register().0),
        ("lend-list", program::lend_list().0), ("lend-prices", program::lend_prices().0),
        ("lend-supply", program::lend_supply().0), ("lend-withdraw", program::lend_withdraw().0),
        ("lend-open", program::lend_open().0), ("lend-repay", program::lend_repay().0),
        ("lend-collateral", program::lend_collateral().0), ("lend-bid", program::lend_bid().0),
        ("lend-insure", program::lend_insure().0), ("curve-create", program::curve_create().0),
        ("curve-trade", program::curve_trade().0), ("configure-curves", program::configure_curves().0),
        ("route", program::route().0),
        ("pay-create", program::pay_create().0), ("pay-manage", program::pay_manage().0),
        ("pay-once", program::pay_once().0), ("pay-refund", program::pay_refund().0),
        ("pay-clock", program::pay_clock().0), ("pay-fund", program::pay_fund().0),
    ];
    let programs: serde_json::Map<String, Value> = programs.into_iter().map(|(n, h)| (n.to_string(), json!(hex(&h)))).collect();

    json!({
        "place_offer": enc(&place_offer),
        "team_vote": enc(&team_vote),
        "lend_insure": enc(&lend_insure),
        "program_ops": program_ops,
        "pay_ops": pay_ops,
        "programs": programs,
        "swap_signed": {
            "seed": hex(&[9u8; 32]),
            "account": hex(&account),
            "chain": 212,
            "valid_until_epoch": 4242,
            "intent": enc(&swap),
            "payload": hex(&payload),
            "frame": hex(&zyn_vm::verify::encode_authorized::<ObjectVm>(&authorized)),
            "typed_intent_digest": hex(digest),
            "typed_struct_hash": hex(&typed),
        },
    })
}

#[test]
fn the_extra_vectors_are_still_what_the_sdk_is_held_to() {
    let path = fixtures().join("rust-extra.json");
    let now = serde_json::to_string_pretty(&extra()).unwrap() + "\n";
    if std::env::var("ZYN_SDK_REGEN").as_deref() == Ok("1") || !path.exists() {
        std::fs::write(&path, &now).unwrap();
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), now, "rust-extra.json drifted from Rust; if the change is intended, ZYN_SDK_REGEN=1 and update the SDK");
}
