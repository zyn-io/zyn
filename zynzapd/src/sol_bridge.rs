//! SOL.zy's bridge (DECISIONS §146): what counts as a deposit into the Solana
//! vault, and the units on either side.
//!
//! A deposit is a finalized, successful transaction that moves native SOL into
//! the vault with one `zyn:<commitment>` memo — the commitment the depositor's
//! Nap made from their Zyn account and a secret. It names no Zyn account; the
//! ledger keeps it waiting under the commitment until that account claims it.
//! A transfer into the vault without the memo is a top-up and credits nobody.
//!
//! Lamports have 9 decimals and Zyn amounts 18, so one lamport is `10^9` in
//! `Fixed` — exact both ways, and an exit that is not a whole number of
//! lamports is refused rather than rounded.

use serde_json::Value;
use zyn_vm::commit::{Encoder, Hash};
use zyn_vm::Fixed;

use crate::burn_watch::memo_commitment;

/// The system program, whose `transfer` moves native SOL.
const SYSTEM_PROGRAM: &str = "11111111111111111111111111111111";
const MEMO_PROGRAMS: [&str; 2] = ["MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr", "Memo1UhkJRfHyvLMcVucJwxXeuD728EqVDDwQDxFMNo"];
/// One lamport in `Fixed`'s units.
pub const LAMPORT: i128 = 1_000_000_000;
/// The network fee one settlement transaction costs, taken from its first
/// payout so the vault never pays out more than Zyn burned.
pub const NETWORK_FEE: u64 = 5_000;

/// The ledger's reference for a Solana transaction: from its signature, so
/// anyone holding the signature can find it.
pub fn tx_ref(signature: &str) -> Hash {
    let mut e = Encoder::new();
    e.bytes(b"objectvm.solana-tx.v1").bytes(signature.as_bytes());
    e.leaf()
}

pub fn fixed_of(lamports: u64) -> Fixed {
    Fixed(lamports as i128 * LAMPORT)
}

/// Whole lamports, or `None` for an amount Solana cannot pay exactly.
pub fn lamports_of(amount: Fixed) -> Option<u64> {
    (amount.0 > 0 && amount.0 % LAMPORT == 0).then(|| u64::try_from(amount.0 / LAMPORT).ok()).flatten()
}

/// A deposit into `vault` in a `jsonParsed` transaction: every system transfer
/// to it, summed, and its one `zyn:` memo.
pub fn decode_deposit(tx: &Value, vault: &str) -> Option<(u64, Hash)> {
    if !tx.pointer("/meta/err").is_none_or(Value::is_null) {
        return None;
    }
    let mut ixs: Vec<&Value> = tx.pointer("/transaction/message/instructions").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
    for set in tx.pointer("/meta/innerInstructions").and_then(Value::as_array).into_iter().flatten() {
        ixs.extend(set.get("instructions").and_then(Value::as_array).into_iter().flatten());
    }
    let mut lamports: u64 = 0;
    let mut commitment: Option<Hash> = None;
    for ix in ixs {
        let program = ix.get("programId").and_then(Value::as_str).unwrap_or("");
        if MEMO_PROGRAMS.contains(&program) {
            if let Some(c) = ix.get("parsed").and_then(Value::as_str).and_then(memo_commitment) {
                if commitment.is_some_and(|x| x != c) {
                    return None;
                }
                commitment = Some(c);
            }
            continue;
        }
        if program != SYSTEM_PROGRAM {
            continue;
        }
        let Some(p) = ix.get("parsed") else { continue };
        if p.get("type").and_then(Value::as_str) != Some("transfer") || p.pointer("/info/destination").and_then(Value::as_str) != Some(vault) {
            continue;
        }
        lamports = lamports.checked_add(p.pointer("/info/lamports").and_then(Value::as_u64)?)?;
    }
    (lamports > 0).then_some(())?;
    Some((lamports, commitment?))
}

/// Every row `getSignaturesForAddress` has newer than the cursor, newest
/// first. `page(before)` asks for one page (`limit` rows, newest first,
/// `until` the cursor, before `before`). One page used to be all that was
/// read: with more than a page of signatures between two passes, the older
/// ones — real deposits among them — were never returned, and the cursor
/// jumped past them (BR-6). Stops early once `found` says enough was seen.
pub fn signatures_since(
    limit: usize,
    mut page: impl FnMut(Option<&str>) -> Result<Vec<Value>, String>,
    found: impl Fn(&[Value]) -> bool,
) -> Result<Vec<Value>, String> {
    let mut all: Vec<Value> = Vec::new();
    loop {
        let before = all.last().and_then(|r| r["signature"].as_str()).map(String::from);
        let rows = page(before.as_deref())?;
        let n = rows.len();
        all.extend(rows);
        if n < limit || found(&all) {
            return Ok(all);
        }
    }
}

/// The payouts of a batch that would succeed, by position: all of them if
/// the batch does, else each one that does alone (and together). `ok`
/// simulates a batch — `Ok(false)` is a refusal, `Err` is that nobody could
/// answer, which stops the pass rather than blame a payout for it. One
/// payout that could not succeed — a sub-rent transfer to a new account, a
/// recipient that rejects ETH — failed the whole batch on every pass, and
/// every exit behind it waited (BR-5).
pub fn payable_subset<T: Clone>(
    items: &[T],
    mut ok: impl FnMut(&[T]) -> Result<bool, String>,
) -> Result<(Vec<usize>, Vec<usize>), String> {
    if items.is_empty() || ok(items)? {
        return Ok(((0..items.len()).collect(), Vec::new()));
    }
    let (mut keep, mut drop) = (Vec::new(), Vec::new());
    for (i, it) in items.iter().enumerate() {
        if ok(std::slice::from_ref(it))? {
            keep.push(i);
        } else {
            drop.push(i);
        }
    }
    // Each alone is not all together: if those still fail, take the first.
    if keep.len() > 1 {
        let together: Vec<T> = keep.iter().map(|i| items[*i].clone()).collect();
        if !ok(&together)? {
            let first = keep.remove(0);
            drop.extend(keep);
            drop.sort_unstable();
            keep = vec![first];
        }
    }
    Ok((keep, drop))
}

/// Exits a bridge has found it cannot pay, kept in `<state>/stuck-exits.json`
/// (`{"<exit index>": "<why>"}`) so they are left out of every later batch
/// instead of blocking it. A human deletes an entry to try it again.
pub fn stuck_exits(path: &std::path::Path) -> std::collections::BTreeMap<u32, String> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<std::collections::BTreeMap<String, String>>(&b).ok())
        .map(|m| m.into_iter().filter_map(|(k, v)| Some((k.parse().ok()?, v))).collect())
        .unwrap_or_default()
}

/// Add `index` to the stuck list with its reason.
pub fn mark_stuck(path: &std::path::Path, index: u32, why: &str) -> Result<(), String> {
    let mut m = stuck_exits(path);
    m.insert(index, why.to_string());
    let out: std::collections::BTreeMap<String, String> = m.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    std::fs::write(path, serde_json::to_vec_pretty(&out).map_err(|e| e.to_string())?).map_err(|e| format!("{}: {e}", path.display()))
}

/// One token's units in `Fixed` (18 decimals), for a mint with `decimals`.
pub fn fixed_of_units(units: u64, decimals: u8) -> Option<Fixed> {
    let scale = 10i128.checked_pow(18u32.checked_sub(decimals as u32)?)?;
    Some(Fixed((units as i128).checked_mul(scale)?))
}

/// Whole token units for `amount`, or `None` for an amount the mint cannot
/// represent exactly.
pub fn units_of(amount: Fixed, decimals: u8) -> Option<u64> {
    let scale = 10i128.checked_pow(18u32.checked_sub(decimals as u32)?)?;
    (amount.0 > 0 && amount.0 % scale == 0).then(|| u64::try_from(amount.0 / scale).ok()).flatten()
}

/// A deposit of an SPL token into the vault's token account `ata` for
/// `mint`: every `transfer`/`transferChecked` into it, summed, and the one
/// `zyn:` memo. A `transferChecked` naming another mint is not this token.
pub fn decode_token_deposit(tx: &Value, ata: &str, mint: &str) -> Option<(u64, Hash)> {
    if !tx.pointer("/meta/err").is_none_or(Value::is_null) {
        return None;
    }
    let mut ixs: Vec<&Value> = tx.pointer("/transaction/message/instructions").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
    for set in tx.pointer("/meta/innerInstructions").and_then(Value::as_array).into_iter().flatten() {
        ixs.extend(set.get("instructions").and_then(Value::as_array).into_iter().flatten());
    }
    let mut units: u64 = 0;
    let mut commitment: Option<Hash> = None;
    for ix in ixs {
        let program = ix.get("programId").and_then(Value::as_str).unwrap_or("");
        if MEMO_PROGRAMS.contains(&program) {
            if let Some(c) = ix.get("parsed").and_then(Value::as_str).and_then(memo_commitment) {
                if commitment.is_some_and(|x| x != c) {
                    return None;
                }
                commitment = Some(c);
            }
            continue;
        }
        if ix.get("program").and_then(Value::as_str) != Some("spl-token") {
            continue;
        }
        let Some(p) = ix.get("parsed") else { continue };
        if p.pointer("/info/destination").and_then(Value::as_str) != Some(ata) {
            continue;
        }
        let amount = match p.get("type").and_then(Value::as_str) {
            Some("transfer") => p.pointer("/info/amount").and_then(Value::as_str)?.parse::<u64>().ok()?,
            Some("transferChecked") => {
                if p.pointer("/info/mint").and_then(Value::as_str) != Some(mint) {
                    continue;
                }
                p.pointer("/info/tokenAmount/amount").and_then(Value::as_str)?.parse::<u64>().ok()?
            }
            _ => continue,
        };
        units = units.checked_add(amount)?;
    }
    (units > 0).then_some(())?;
    Some((units, commitment?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const VAULT: &str = "7KacSYXuVhKSf8dpXcLY3qFZQYiZg2m6vKh4m1HxKZmA";

    fn tx(ixs: Value) -> Value {
        json!({ "meta": { "err": null, "innerInstructions": [] }, "transaction": { "message": { "instructions": ixs } } })
    }
    fn transfer(to: &str, lamports: u64) -> Value {
        json!({ "program": "system", "programId": SYSTEM_PROGRAM, "parsed": { "type": "transfer", "info": { "source": "x", "destination": to, "lamports": lamports } } })
    }
    fn memo(t: &str) -> Value {
        json!({ "program": "spl-memo", "programId": MEMO_PROGRAMS[0], "parsed": t })
    }

    #[test]
    fn a_memoed_transfer_to_the_vault_is_a_deposit_and_nothing_else_is() {
        let c = format!("zyn:{}", "ab".repeat(32));
        assert_eq!(decode_deposit(&tx(json!([transfer(VAULT, 250_000_000), memo(&c)])), VAULT), Some((250_000_000, [0xab; 32])));
        assert_eq!(decode_deposit(&tx(json!([transfer(VAULT, 1), transfer(VAULT, 2), memo(&c)])), VAULT).unwrap().0, 3);
        assert_eq!(decode_deposit(&tx(json!([transfer(VAULT, 5)])), VAULT), None, "a top-up credits nobody");
        assert_eq!(decode_deposit(&tx(json!([transfer("elsewhere", 5), memo(&c)])), VAULT), None);
        let mut failed = tx(json!([transfer(VAULT, 5), memo(&c)]));
        failed["meta"]["err"] = json!({"InstructionError": [0, "x"]});
        assert_eq!(decode_deposit(&failed, VAULT), None);
    }

    #[test]
    fn a_memoed_token_transfer_into_the_vault_account_is_a_deposit() {
        let c = format!("zyn:{}", "cd".repeat(32));
        let checked = |dest: &str, mint: &str, amount: &str| {
            json!({ "program": "spl-token", "programId": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA", "parsed": { "type": "transferChecked", "info": { "destination": dest, "mint": mint, "tokenAmount": { "amount": amount, "decimals": 6 } } } })
        };
        let ok = tx(json!([checked("ATA1", "MINT1", "17000000"), memo(&c)]));
        assert_eq!(decode_token_deposit(&ok, "ATA1", "MINT1"), Some((17_000_000, [0xcd; 32])));
        assert_eq!(decode_token_deposit(&tx(json!([checked("ATA1", "OTHER", "5"), memo(&c)])), "ATA1", "MINT1"), None, "another mint");
        assert_eq!(decode_token_deposit(&tx(json!([checked("ATA2", "MINT1", "5"), memo(&c)])), "ATA1", "MINT1"), None, "another account");
        assert_eq!(decode_token_deposit(&tx(json!([checked("ATA1", "MINT1", "5")])), "ATA1", "MINT1"), None, "no code, no deposit");
    }

    #[test]
    fn a_zero_commitment_is_a_top_up() {
        let tx = tx(json!([transfer(VAULT, 1), memo(&format!("zyn:{}", "0".repeat(64)))]));
        assert_eq!(decode_deposit(&tx, VAULT), None, "BR-4: it would stop the bridge, and it names nobody");
    }

    /// BR-6: more signatures than one page since the cursor are all read.
    #[test]
    fn deposits_page_until_the_cursor() {
        let sigs: Vec<Value> = (0..2_500).rev().map(|i| json!({ "signature": format!("s{i}") })).collect();
        let mut asked = Vec::new();
        let got = signatures_since(1000, |before| {
            asked.push(before.map(String::from));
            let start = before.map_or(0, |b| sigs.iter().position(|r| r["signature"] == b).unwrap() + 1);
            Ok(sigs[start..(start + 1000).min(sigs.len())].to_vec())
        }, |_| false)
        .unwrap();
        assert_eq!(got.len(), 2_500, "every signature since the cursor");
        assert_eq!(got.first().unwrap()["signature"], "s2499");
        assert_eq!(got.last().unwrap()["signature"], "s0");
        assert_eq!(asked, vec![None, Some("s1500".into()), Some("s500".into())]);
    }

    /// BR-7: the execution is found behind any number of later signatures,
    /// and the reading stops once it is.
    #[test]
    fn the_execution_is_found_behind_sixty_later_signatures() {
        let sigs: Vec<Value> = (0..200).rev().map(|i| json!({ "signature": format!("s{i}"), "exec": i == 139 })).collect();
        let mut pages = 0;
        let got = signatures_since(50, |before| {
            pages += 1;
            let start = before.map_or(0, |b| sigs.iter().position(|r| r["signature"] == b).unwrap() + 1);
            Ok(sigs[start..(start + 50).min(sigs.len())].to_vec())
        }, |rows| rows.iter().any(|r| r["exec"] == true))
        .unwrap();
        assert!(got.iter().any(|r| r["exec"] == true));
        assert_eq!(pages, 2, "read only as far as needed");
    }

    /// BR-5: a payout that would fail is left out; the rest go.
    #[test]
    fn a_payout_that_fails_simulation_is_left_out() {
        let bad = |b: &[u32]| Ok::<_, String>(!b.contains(&7));
        assert_eq!(payable_subset(&[1, 7, 3], bad).unwrap(), (vec![0, 2], vec![1]));
        assert_eq!(payable_subset(&[1, 3], bad).unwrap(), (vec![0, 1], vec![]));
        // Fine alone, failing together (the vault can afford one): the first goes.
        let one = |b: &[u32]| Ok::<_, String>(b.len() == 1);
        assert_eq!(payable_subset(&[1, 2, 3], one).unwrap(), (vec![0], vec![1, 2]));
        // Nobody could answer: the pass stops, nobody is blamed.
        assert!(payable_subset(&[1, 2], |_: &[u32]| Err("rpc down".to_string())).is_err());
    }

    #[test]
    fn a_stuck_exit_is_remembered_until_a_human_clears_it() {
        let p = std::env::temp_dir().join(format!("zyn-stuck-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&p);
        assert!(stuck_exits(&p).is_empty());
        mark_stuck(&p, 12, "the payouts would fail").unwrap();
        assert_eq!(stuck_exits(&p).get(&12).map(String::as_str), Some("the payouts would fail"));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn token_units_are_exact_both_ways() {
        assert_eq!(fixed_of_units(1_000_000, 6), Some(Fixed::whole(1)), "one TESTZ is one TESTZ.zy");
        assert_eq!(units_of(Fixed::whole(17), 6), Some(17_000_000));
        assert_eq!(units_of(Fixed(1), 6), None, "not rounded");
        assert_eq!(fixed_of_units(1, 19), None, "more decimals than Zyn carries");
    }

    #[test]
    fn lamports_are_exact_both_ways() {
        assert_eq!(fixed_of(1), Fixed(LAMPORT));
        assert_eq!(lamports_of(fixed_of(123_456_789)), Some(123_456_789));
        assert_eq!(lamports_of(Fixed(LAMPORT + 1)), None, "not rounded");
        assert_eq!(lamports_of(Fixed(0)), None);
        assert_eq!(fixed_of(1_000_000_000), Fixed::whole(1), "one SOL is one SOL.zy");
    }
}

// ---------------------------------------------------------------------------
// The private channel's pools (DECISIONS §158): one program account per size,
// whose log events say what happened — `deposit`, `exit`, `to_zyn`,
// `to_address`, `authority` — as `sol_log_data` fields.

/// The pool account for `lamports`, under the pool program.
pub fn pool_address(program: &[u8; 32], lamports: u64) -> [u8; 32] {
    zyn_bridge::solana::find_program_address(&[b"pool", &lamports.to_le_bytes()], program).0
}

/// Standard base64, padded: what Solana's RPC takes for a transaction.
pub fn base64_encode(b: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { A[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    out
}

pub fn base64(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let s = s.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &c in s {
        acc = (acc << 6) | val(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// The pool program's events in a transaction: only `Program data:` lines
/// logged while the pool program itself was running (another program's data
/// lines are not the pool's). Each event is its fields, the first its name.
pub fn pool_events(tx: &Value, program: &str) -> Vec<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    if !tx["meta"]["err"].is_null() {
        return out;
    }
    let mut stack: Vec<bool> = Vec::new();
    for l in tx["meta"]["logMessages"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        if let Some(rest) = l.strip_prefix("Program ") {
            if rest.contains(" invoke [") {
                stack.push(rest.starts_with(program));
                continue;
            }
            if rest.ends_with(" success") || rest.contains(" failed") {
                stack.pop();
                continue;
            }
        }
        if let Some(data) = l.strip_prefix("Program data: ") {
            if stack.last() == Some(&true) {
                if let Some(fields) = data.split(' ').map(base64).collect::<Option<Vec<_>>>() {
                    out.push(fields);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod pool_tests {
    use super::*;

    #[test]
    fn the_pool_addresses_are_the_ones_devnet_made() {
        let program = zyn_custody::solana::pubkey("E23vFbDLbmv8Dq4SoHJNYHHmZBVtf3dqNpxT9WT6HX9Q").unwrap();
        let b58 = |k: [u8; 32]| zyn_custody::solana::base58_encode(&k);
        assert_eq!(b58(pool_address(&program, 100_000_000)), "69mZekEFSECzXh18YpgjqcNsAJUCrqHTAYN6WrjDJetz");
        assert_eq!(b58(pool_address(&program, 1_000_000_000)), "DfdoPispyMfDuwRQuDetjkFHQ5brgPDaZBjLu3qeA9QE");
        assert_eq!(b58(pool_address(&program, 10_000_000_000)), "DBmc6B4CyGzcXGretAFuFvo3W4iebFncqzJ1PGxzDa1S");
    }

    #[test]
    fn only_the_pool_programs_own_data_lines_count() {
        let p = "E23vFbDLbmv8Dq4SoHJNYHHmZBVtf3dqNpxT9WT6HX9Q";
        let tx = serde_json::json!({ "meta": { "err": null, "logMessages": [
            "Program ComputeBudget111111111111111111111111111111 invoke [1]",
            "Program ComputeBudget111111111111111111111111111111 success",
            "Program Other1111111111111111111111111111111111111 invoke [1]",
            "Program data: dG9fenlu AAEC",
            "Program Other1111111111111111111111111111111111111 success",
            format!("Program {p} invoke [1]"),
            "Program 11111111111111111111111111111111 invoke [2]",
            "Program 11111111111111111111111111111111 success",
            "Program data: dG9fenlu AAEC AwQF",
            format!("Program {p} consumed 105088 of 400000 compute units"),
            format!("Program {p} success"),
        ]}});
        let ev = pool_events(&tx, p);
        assert_eq!(ev.len(), 1, "the other program's data line is not the pool's");
        assert_eq!(ev[0][0], b"to_zyn");
        assert_eq!(ev[0][1], vec![0, 1, 2]);
        assert_eq!(ev[0][2], vec![3, 4, 5]);
        let failed = serde_json::json!({ "meta": { "err": {"InstructionError": [0, "x"]}, "logMessages": [format!("Program {p} invoke [1]"), "Program data: dG9fenlu"] }});
        assert!(pool_events(&failed, p).is_empty(), "a failed transaction says nothing");
    }
}

/// A private exit's destination (§158.4): not an address but a note for a
/// pool — `"zyn-pool" ‖ size (u64 LE) ‖ commitment`, 48 bytes. Revealed like
/// an address; the bridge inserts the note instead of paying anyone, and the
/// holder spends it to an address of their choice later.
pub const POOL_DESTINATION: &[u8; 8] = b"zyn-pool";

pub fn pool_destination(lamports: u64, commitment: &[u8; 32]) -> [u8; 48] {
    let mut out = [0u8; 48];
    out[..8].copy_from_slice(POOL_DESTINATION);
    out[8..16].copy_from_slice(&lamports.to_le_bytes());
    out[16..].copy_from_slice(commitment);
    out
}

/// A revealed destination read as a pool note, if it is one.
pub fn as_pool_destination(address: &[u8]) -> Option<(u64, [u8; 32])> {
    if address.len() != 48 || &address[..8] != POOL_DESTINATION {
        return None;
    }
    Some((u64::from_le_bytes(address[8..16].try_into().ok()?), address[16..].try_into().ok()?))
}

#[cfg(test)]
mod pool_destination_tests {
    use super::*;

    #[test]
    fn a_pool_destination_reads_back_and_nothing_else_passes_for_one() {
        let c = [7u8; 32];
        let d = pool_destination(1_000_000_000, &c);
        assert_eq!(as_pool_destination(&d), Some((1_000_000_000, c)));
        assert_eq!(as_pool_destination(&[1u8; 32]), None, "an ordinary address");
        let mut forged = d;
        forged[0] = b'Z';
        assert_eq!(as_pool_destination(&forged), None);
    }
}
