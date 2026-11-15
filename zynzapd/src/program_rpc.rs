//! What the node answers about programs (`objectvm::programs`): their
//! records, their code, read-only views, the chain's terms, and the events
//! they emitted.
//!
//! Everything here is public on purpose, like a pool's reserves: a program
//! is a public object. What is **not** served is who deployed or called one:
//! an account that created a program is not named (a program that created
//! one is), and events carry only what a program chose to emit.
//!
//! The event index is derived, not consensus: rebuilt from receipts as the
//! node applies intents, appended to `chain-<id>.events` so it survives a
//! restart, and bounded per program in memory ([`MAX_PER_PROGRAM`]). A
//! verifier that wants the whole history replays the journal.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};

use objectvm::programs::{self, MAX_CYCLES};
use objectvm::{ObjectVm, Receipt};
use zyn_vm::spec::MicrochainVm;
use serde_json::{json, Value};

/// Events kept in memory per program; older ones stay in the file.
pub const MAX_PER_PROGRAM: usize = 10_000;
/// Events kept in memory in all: past it, the busiest program's oldest go.
pub const MAX_IN_MEMORY: usize = 200_000;
/// The most events one request returns.
pub const MAX_PAGE: usize = 500;
/// Cycles a view may use when the request names none.
pub const VIEW_CYCLES: u64 = 10_000_000;
/// Views hold the node while they run, so their cycles are budgeted: per
/// client (the relay's `$zyn_client`, else the peer) and in all, per second.
/// In all, half a second of the node's time a second at ~200M cycles a
/// second, so intents always get the other half; a client, a twentieth. When
/// many clients ask at once the views run short and say so ("try again"):
/// views are best effort, intents are not.
pub const VIEW_CYCLES_PER_CLIENT_SECOND: u64 = 10_000_000;
pub const VIEW_CYCLES_PER_SECOND: u64 = 100_000_000;

/// The view budget: cycles spent this second, per client and in all.
#[derive(Default)]
pub struct ViewBudget {
    second: u64,
    total: u64,
    by_client: BTreeMap<String, u64>,
}

impl ViewBudget {
    pub const fn new() -> ViewBudget {
        ViewBudget { second: 0, total: 0, by_client: BTreeMap::new() }
    }

    /// Only forward: a clock read before a wait never resets a newer second.
    fn roll(&mut self, now: u64) {
        if now > self.second {
            self.second = now;
            self.total = 0;
            self.by_client.clear();
        }
    }

    /// Reserve what `client` may still spend this second, charged now, so
    /// two views waiting on the node at once cannot both spend one budget.
    /// `None` when it or everyone has spent theirs. Hand what was not used
    /// back with [`ViewBudget::refund`], with the second this returned.
    pub fn take(&mut self, client: &str, now: u64) -> Option<(u64, u64)> {
        self.roll(now);
        let mine = VIEW_CYCLES_PER_CLIENT_SECOND.saturating_sub(self.by_client.get(client).copied().unwrap_or(0));
        let all = VIEW_CYCLES_PER_SECOND.saturating_sub(self.total);
        let left = mine.min(all);
        if left == 0 {
            return None;
        }
        self.total += left;
        *self.by_client.entry(client.to_string()).or_insert(0) += left;
        Some((left, self.second))
    }

    /// Give back the unused part of a reservation made in `second`. A
    /// second already rolled past has nothing to give back to.
    pub fn refund(&mut self, client: &str, second: u64, unused: u64) {
        if second != self.second {
            return;
        }
        self.total = self.total.saturating_sub(unused);
        if let Some(e) = self.by_client.get_mut(client) {
            *e = e.saturating_sub(unused);
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

pub fn hash32(s: &str) -> Option<[u8; 32]> {
    unhex(s.strip_prefix("0x").unwrap_or(s))?.try_into().ok()
}

/// One event as served.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub seq: u64,
    pub epoch: u64,
    pub topic: [u8; 32],
    pub data: Vec<u8>,
}

impl Row {
    fn json(&self, program: &[u8; 32]) -> Value {
        json!({ "seq": self.seq, "epoch": self.epoch, "program": hex(program), "topic": hex(&self.topic), "data": hex(&self.data) })
    }
}

/// Recent events by program, and the file that keeps all of them.
#[derive(Default)]
pub struct Events {
    by_program: BTreeMap<[u8; 32], VecDeque<Row>>,
    total: usize,
    file: Option<PathBuf>,
}

impl Events {
    /// Load `dir/chain-<chain>.events`, keeping the last
    /// [`MAX_PER_PROGRAM`] of each program.
    pub fn open(dir: &Path, chain: u32) -> Events {
        let file = dir.join(format!("chain-{chain}.events"));
        let mut e = Events { by_program: BTreeMap::new(), total: 0, file: Some(file.clone()) };
        // A line at a time: the file holds every event ever, memory the caps.
        if let Ok(f) = std::fs::File::open(&file) {
            use std::io::BufRead;
            for line in std::io::BufReader::new(f).lines() {
                let Ok(line) = line else { break };
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                let (Some(p), Some(t), Some(d)) = (
                    v["program"].as_str().and_then(hash32),
                    v["topic"].as_str().and_then(hash32),
                    v["data"].as_str().and_then(unhex),
                ) else {
                    continue;
                };
                e.push(p, Row { seq: v["seq"].as_u64().unwrap_or(0), epoch: v["epoch"].as_u64().unwrap_or(0), topic: t, data: d });
            }
        }
        e
    }

    fn push(&mut self, program: [u8; 32], row: Row) {
        let q = self.by_program.entry(program).or_default();
        q.push_back(row);
        self.total += 1;
        if q.len() > MAX_PER_PROGRAM {
            q.pop_front();
            self.total -= 1;
        }
        // Over the cap, trim to nine tenths in one pass, from the busiest
        // programs down: find the highest per-program cap the total fits
        // under, and only queues above it lose their oldest rows. A program
        // that emits little keeps all of it however much another emits.
        // One sort of the programs per many thousand events.
        if self.total > MAX_IN_MEMORY {
            let keep = MAX_IN_MEMORY - MAX_IN_MEMORY / 10;
            let mut lens: Vec<usize> = self.by_program.values().map(|q| q.len()).collect();
            lens.sort_unstable();
            let mut cap = usize::MAX;
            let mut below = 0usize;
            for (i, &len) in lens.iter().enumerate() {
                let rest = lens.len() - i;
                if below + len * rest > keep {
                    cap = (keep - below) / rest;
                    break;
                }
                below += len;
            }
            self.total = 0;
            for q in self.by_program.values_mut() {
                while q.len() > cap {
                    q.pop_front();
                }
                self.total += q.len();
            }
            self.by_program.retain(|_, q| !q.is_empty());
        }
    }

    /// Record what an applied intent emitted. A refused intent emitted
    /// nothing, whatever its receipts say.
    pub fn record(&mut self, seq: u64, epoch: u64, receipts: &[Receipt]) {
        if receipts.iter().any(ObjectVm::rejected) {
            return;
        }
        let mut lines = String::new();
        for r in receipts {
            if let Receipt::ProgramEvent { program, topic, data } = r {
                let row = Row { seq, epoch, topic: *topic, data: data.clone() };
                lines.push_str(&row.json(program).to_string());
                lines.push('\n');
                self.push(*program, row);
            }
        }
        if let (false, Some(f)) = (lines.is_empty(), &self.file) {
            if let Ok(mut out) = std::fs::OpenOptions::new().create(true).append(true).open(f) {
                let _ = out.write_all(lines.as_bytes());
            }
        }
    }

    /// Events of `program` after `after_seq`, oldest first, at most `limit`;
    /// `topic` filters.
    pub fn page(&self, program: &[u8; 32], after_seq: u64, topic: Option<[u8; 32]>, limit: usize) -> Value {
        let rows: Vec<Value> = self
            .by_program
            .get(program)
            .into_iter()
            .flatten()
            .filter(|r| r.seq > after_seq && topic.is_none_or(|t| t == r.topic))
            .take(limit.clamp(1, MAX_PAGE))
            .map(|r| r.json(program))
            .collect();
        json!({ "events": rows })
    }
}

/// `zyn_program`: one program's public record.
pub fn program(vm: &ObjectVm, addr: &[u8; 32]) -> Value {
    let Some(p) = vm.programs.programs.get(addr) else { return Value::Null };
    // The admin and an account that deployed it are accounts: not named,
    // like every account here. Whether the code can change is what a user
    // needs, and it is served.
    let created_by_program = vm.programs.programs.contains_key(&p.creator).then(|| hex(&p.creator));
    let balances: Vec<Value> = p.balances.iter().map(|(a, v)| json!({ "asset": hex(a), "amount": v.0.to_string() })).collect();
    let issued: Vec<Value> = vm
        .programs
        .assets
        .iter()
        .filter(|(_, (issuer, _))| issuer == addr)
        .map(|(a, (_, tag))| json!({ "asset": hex(a), "tag": hex(tag), "supply": vm.issued.get(a).map_or(0, |s| s.0).to_string() }))
        .collect();
    json!({
        "program": hex(addr),
        "code": hex(&p.code),
        "call_program": hex(&programs::call_program(&p.code).0),
        "upgradable": p.admin.is_some(),
        "created_by_program": created_by_program,
        "allowance": p.allowance,
        "used": p.used,
        "entries": p.storage.len(),
        "balances": balances,
        "issued": issued,
    })
}

/// `zyn_code`: the bytes of uploaded code, so anyone can check what a
/// program runs (rebuild it and compare, or disassemble it).
pub fn code(vm: &ObjectVm, h: &[u8; 32]) -> Value {
    match vm.programs.codes.get(h) {
        None => Value::Null,
        Some(c) => json!({ "code": hex(h), "size": c.bytes.len(), "bytes": hex(&c.bytes) }),
    }
}

/// `zyn_programTerms`: what deploying costs here, or null when programs are
/// closed.
pub fn terms(vm: &ObjectVm) -> Value {
    let active = vm.programs_active();
    match vm.programs.terms {
        Some(t) if active => json!({
            "fee_asset": hex(&t.fee_asset),
            "byte_price": t.byte_price.0.to_string(),
            "cycle_price": t.cycle_price.0.to_string(),
            "max_cycles": t.max_cycles,
            "program_overhead": programs::PROGRAM_OVERHEAD,
            "entry_overhead": programs::ENTRY_OVERHEAD,
            "max_code": programs::MAX_CODE,
            "max_input": programs::MAX_INPUT,
            "deploy_program": hex(&programs::deploy_program().0),
            "fund_program": hex(&programs::fund_program().0),
            "admin_program": hex(&programs::admin_program().0),
        }),
        _ => Value::Null,
    }
}

/// `zyn_view`: run a program read-only.
pub fn view(vm: &ObjectVm, addr: &[u8; 32], input: &[u8], max_cycles: Option<u64>) -> Result<Value, String> {
    if !vm.programs_active() {
        return Err("programs are not active on this chain".into());
    }
    if input.len() > programs::MAX_INPUT {
        return Err("the input is too long".into());
    }
    // A view holds the node while it runs: its budget is a read's, not a call's.
    let cycles = max_cycles.unwrap_or(VIEW_CYCLES).clamp(1, VIEW_CYCLES.min(MAX_CYCLES));
    match vm.view(addr, input, cycles) {
        Ok((out, used)) => Ok(json!({ "output": hex(&out), "cycles": used })),
        Err(f) => Ok(json!({
            "failed": { "program": hex(&f.program), "code": f.code, "message": String::from_utf8_lossy(&f.message) }
        })),
    }
}

fn need32(v: Option<&str>, name: &str) -> Result<[u8; 32], String> {
    v.and_then(hash32).ok_or_else(|| format!("{name} is not 32 hex bytes"))
}

fn opt32(v: Option<&str>, name: &str) -> Result<Option<[u8; 32]>, String> {
    v.map(|s| hash32(s).ok_or_else(|| format!("{name} is not 32 hex bytes"))).transpose()
}

/// `zyn_program { program }`.
pub fn rpc_program(vm: &ObjectVm, program_hex: Option<&str>) -> Result<Value, String> {
    Ok(program(vm, &need32(program_hex, "program")?))
}

/// `zyn_code { code }`.
pub fn rpc_code(vm: &ObjectVm, code_hex: Option<&str>) -> Result<Value, String> {
    Ok(code(vm, &need32(code_hex, "code")?))
}

/// `zyn_view { program, input?, max_cycles? }`. A view has no caller: none
/// is taken, so nobody can make a program believe a view comes from them.
/// `budget` caps the cycles (the client's share of [`ViewBudget`]).
pub fn rpc_view(vm: &ObjectVm, program_hex: Option<&str>, input: Option<&str>, max_cycles: Option<&str>, budget: u64) -> Result<Value, String> {
    let a = need32(program_hex, "program")?;
    let input = match input {
        None => Vec::new(),
        Some(s) => unhex(s.strip_prefix("0x").unwrap_or(s)).ok_or("input is not hex")?,
    };
    let cycles = match max_cycles {
        None => VIEW_CYCLES,
        Some(s) => s.parse::<u64>().map_err(|_| "max_cycles is not a number")?,
    };
    view(vm, &a, &input, Some(cycles.min(budget)))
}

/// `zyn_programEvents { program, after_seq?, topic?, limit? }`.
pub fn rpc_events(events: &Events, program_hex: Option<&str>, after_seq: Option<&str>, topic: Option<&str>, limit: Option<&str>) -> Result<Value, String> {
    let a = need32(program_hex, "program")?;
    let after = after_seq.map(|s| s.parse::<u64>().map_err(|_| "after_seq is not a number")).transpose()?.unwrap_or(0);
    let limit = limit.map(|s| s.parse::<usize>().map_err(|_| "limit is not a number")).transpose()?.unwrap_or(100);
    Ok(events.page(&a, after, opt32(topic, "topic")?, limit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_are_budgeted_per_client_and_in_all() {
        let mut b = ViewBudget::new();
        let (got, s) = b.take("a", 1).unwrap();
        assert_eq!(got, VIEW_CYCLES_PER_CLIENT_SECOND);
        assert_eq!(b.take("a", 1), None, "reserved at admission: a second view waiting on the node gets nothing");
        b.refund("a", s, got - 1_000);
        assert_eq!(b.take("a", 1).map(|x| x.0), Some(got - 1_000), "what was not used comes back");
        assert!(b.take("b", 1).is_some(), "b has its own");
        for i in 0..10 {
            let _ = b.take(&format!("c{i}"), 1);
        }
        assert_eq!(b.take("d", 1), None, "nobody, once the second's total is reserved");
        // A clock read before a wait does not reset a newer second.
        assert!(b.take("e", 3).is_some());
        assert_eq!(b.take("a", 2).map(|x| x.1), Some(3), "an older reading counts in the newer second");
        b.refund("e", 1, 5);
        assert!(b.take("a", 4).is_some(), "a new second");
    }

    #[test]
    fn a_flood_from_one_program_trims_only_the_busiest() {
        let mut e = Events::default();
        let row = |seq| Row { seq, epoch: 0, topic: [0; 32], data: Vec::new() };
        for seq in 0..5 {
            e.push([1; 32], row(seq));
        }
        for p in 2..=21u8 {
            for seq in 0..MAX_PER_PROGRAM as u64 {
                e.push([p; 32], row(seq));
            }
        }
        assert!(e.total <= MAX_IN_MEMORY);
        assert_eq!(e.by_program[&[1; 32]].len(), 5, "the quiet program keeps every row");
        // The busy ones were trimmed, and keep their newest rows.
        let q = &e.by_program[&[2; 32]];
        assert!(q.len() < MAX_PER_PROGRAM);
        assert_eq!(q.back().unwrap().seq, MAX_PER_PROGRAM as u64 - 1);
        assert_eq!(e.total, e.by_program.values().map(|q| q.len()).sum::<usize>());
    }

    #[test]
    fn the_event_index_is_bounded_in_all_and_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("zyn-events-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut e = Events::open(&dir, 7);
        let ev = |p: u8| Receipt::ProgramEvent { program: [p; 32], topic: [9; 32], data: vec![p] };
        e.record(1, 0, &[ev(1), ev(2)]);
        e.record(2, 0, &[ev(1)]);
        // A refused intent's receipts record nothing.
        e.record(3, 0, &[Receipt::Refused("no"), ev(1)]);
        assert_eq!(e.page(&[1; 32], 0, None, 100)["events"].as_array().unwrap().len(), 2);
        let back = Events::open(&dir, 7);
        assert_eq!(back.page(&[1; 32], 0, None, 100), e.page(&[1; 32], 0, None, 100));
        assert_eq!(back.total, 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
