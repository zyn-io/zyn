//! Nap's Zcash wallet, for the browser.
//!
//! The desktop wallet (`zynzapd::wallet`) with its socket taken out. Keys,
//! scanning, the note trees and the payout builder are the same
//! `zyn_custody` code the desktop runs; what changes is who does the IO. The
//! desktop asks its block server directly. A browser cannot open a TCP
//! socket, so here the page carries the frames: this crate says what to ask
//! for (`*_request`), the page posts it to the block server's HTTP door, and
//! hands the reply back. Nothing leaves the page but those requests, and none
//! of them names a key or a shielded address.
//!
//! The saved state is the desktop's `ZYNWAL01` format byte for byte, so a
//! state written by one can be read by the other.

use orchard::bundle::BundleVersion;
use orchard::circuit::ProvingKey;
use orchard::keys::{
    FullViewingKey, PreparedIncomingViewingKey, Scope, SpendAuthorizingKey, SpendingKey,
};
use orchard::ValuePool;
use serde_json::{json, Value};
use zcash_protocol::consensus::{Network, NetworkConstants, NetworkUpgrade, Parameters};
use zyn_custody::compact::{self, CompactBlock, Hit};
use zyn_custody::lightd::{decode, request, unwrap_reply, Utxo, NET_MAINNET, NET_TESTNET};
use zyn_custody::notes::{HeldNote, NoteStore};
use zyn_custody::payout::{self, Destination, Envelope, Payment};
use zyn_custody::pq::{self, BonsaiKey, Coin};
use zyn_custody::shielded::VaultKeys;
use zyn_custody::transparent::{self, Receiver};

#[cfg(target_arch = "wasm32")]
mod web;

/// How far behind the tip a block must be before it is scanned. The
/// desktop's figure, so both see the same balance at the same moment.
pub const CONFIRMATIONS: u64 = 3;
const STATE_MAGIC: &[u8; 8] = b"ZYNWAL01";

pub fn network_named(name: &str) -> Result<Network, String> {
    match name {
        "mainnet" => Ok(Network::MainNetwork),
        "testnet" => Ok(Network::TestNetwork),
        other => Err(format!("{other} is not mainnet or testnet")),
    }
}

/// The ZIP-32 Orchard spending key for `account` of a BIP-39 phrase: what
/// desktop Nap derives from the same words (`KeyMaterial::spending_key`).
/// The page seals these 32 bytes; the phrase itself is not kept.
pub fn spending_key_from_phrase(
    phrase: &str,
    passphrase: &str,
    network: Network,
    account: u32,
) -> Result<[u8; 32], String> {
    let words = bip39::Mnemonic::parse_in(bip39::Language::English, phrase.trim())
        .map_err(|e| format!("invalid recovery phrase: {e}"))?;
    let seed = words.to_seed(passphrase);
    let id = zip32::AccountId::try_from(account)
        .map_err(|_| "account must be below 2^31".to_string())?;
    let sk = SpendingKey::from_zip32_seed(&seed, network.coin_type(), id)
        .map_err(|e| format!("cannot derive the Zcash account: {e}"))?;
    Ok(*sk.to_bytes())
}

/// The transparent secret key at BIP-44 `m/44'/coin_type'/account'/0/0` of
/// a BIP-39 phrase: the desktop's receiver (`zynzapd::wallet::receiver`) and
/// the path other Zcash wallets derive from the same words, so funds at this
/// address can always be swept elsewhere. The page seals these 32 bytes
/// beside the Orchard key; the phrase itself is not kept.
pub fn transparent_key_from_phrase(
    phrase: &str,
    passphrase: &str,
    network: Network,
    account: u32,
) -> Result<[u8; 32], String> {
    let words = bip39::Mnemonic::parse_in(bip39::Language::English, phrase.trim())
        .map_err(|e| format!("invalid recovery phrase: {e}"))?;
    let seed = words.to_seed(passphrase);
    let r = Receiver::derive(&network, &seed, account, 0)
        .ok_or("cannot derive the transparent key")?;
    Ok(r.secret().secret_bytes())
}

/// The post-quantum (Bonsai) key secret for `account` of a BIP-39 phrase:
/// ZIP 333's `K · S` (60 bytes) at `m_pq/333'/coin_type'/account'/0'/0'`,
/// the path every wallet that follows ZIP 333 derives from the same words.
/// The page seals these 60 bytes beside the other keys.
pub fn bonsai_key_from_phrase(
    phrase: &str,
    passphrase: &str,
    network: Network,
    account: u32,
) -> Result<[u8; 60], String> {
    let words = bip39::Mnemonic::parse_in(bip39::Language::English, phrase.trim())
        .map_err(|e| format!("invalid recovery phrase: {e}"))?;
    let seed = words.to_seed(passphrase);
    pq::derive_secret(&seed, network.network_type(), account, 0).map_err(|e| e.to_string())
}

/// The context a Bonsai key signs Zyn intents under (`zyn_vm::auth::BONSAI_CONTEXT`).
pub const ZYN_BONSAI_CONTEXT: &[u8] = b"zyn.auth.v1";

fn zyn_bonsai_key(secret: &[u8]) -> Result<BonsaiKey, String> {
    let secret: &[u8; 60] = secret
        .try_into()
        .map_err(|_| "a Bonsai key secret is 60 bytes".to_string())?;
    Ok(BonsaiKey::from_secret(secret))
}

/// The public key of a post-quantum Zyn account key (60-byte secret, which
/// the page derives from the phrase by its own salt, apart from ZIP 333's):
/// 40 bytes. The account is `account_of(Bonsai, key)`.
pub fn zyn_bonsai_public_key(secret: &[u8]) -> Result<[u8; 40], String> {
    Ok(zyn_bonsai_key(secret)?.public_key())
}

/// A Bonsai signature over a Zyn signing payload, as a chain that accepts
/// Bonsai accounts checks it.
pub fn zyn_bonsai_sign(secret: &[u8], payload: &[u8]) -> Result<Vec<u8>, String> {
    zyn_bonsai_key(secret)?
        .sign(payload, ZYN_BONSAI_CONTEXT)
        .map(|s| s.to_vec())
        .map_err(|e| e.to_string())
}

const NO_TRANSPARENT: &str = "this wallet has no transparent key yet";
const NO_BONSAI: &str = "this wallet has no post-quantum key yet";
const PQ_MAGIC: &[u8; 4] = b"PQ01";

/// One thing a sync saw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Received {
        pool: ValuePool,
        zatoshi: u64,
        height: u64,
        txid: [u8; 32],
        memo: String,
    },
    Spent {
        pool: ValuePool,
        zatoshi: u64,
        height: u64,
        txid: [u8; 32],
    },
    /// A post-quantum coin paid to this wallet's Bonsai address.
    PqReceived {
        zatoshi: u64,
        height: u64,
        txid: [u8; 32],
    },
    /// One of them spent (shielded).
    PqSpent {
        zatoshi: u64,
        height: u64,
        txid: [u8; 32],
    },
}

impl Event {
    pub fn json(&self) -> Value {
        match self {
            Event::Received {
                pool,
                zatoshi,
                height,
                txid,
                memo,
            } => json!({"kind": "received", "pool": pool_name(*pool), "zatoshi": zatoshi,
                        "height": height, "txid": txid_hex(txid), "memo": memo}),
            Event::Spent {
                pool,
                zatoshi,
                height,
                txid,
            } => json!({"kind": "spent", "pool": pool_name(*pool), "zatoshi": zatoshi,
                        "height": height, "txid": txid_hex(txid)}),
            Event::PqReceived { zatoshi, height, txid } => json!({"kind": "received", "pool": "bonsai",
                        "zatoshi": zatoshi, "height": height, "txid": txid_hex(txid), "memo": ""}),
            Event::PqSpent { zatoshi, height, txid } => json!({"kind": "spent", "pool": "bonsai",
                        "zatoshi": zatoshi, "height": height, "txid": txid_hex(txid)}),
        }
    }
}

fn pool_name(p: ValuePool) -> &'static str {
    match p {
        ValuePool::Orchard => "orchard",
        ValuePool::Ironwood => "ironwood",
    }
}

/// An output as `txid:index`, the txid as explorers show it.
fn outpoint(u: &Utxo) -> String {
    format!("{}:{}", txid_hex(&u.txid), u.index)
}

/// The txid as explorers show it: byte-reversed hex.
pub fn txid_hex(txid: &[u8; 32]) -> String {
    txid.iter().rev().map(|b| format!("{b:02x}")).collect()
}

/// A memo as text, as the desktop shows it: nothing for "no memo", UTF-8 as
/// typed, anything else as hex.
pub fn memo_text(memo: &[u8]) -> String {
    if memo.first() == Some(&0xF6) || memo.iter().all(|b| *b == 0) {
        return String::new();
    }
    let end = memo.iter().rposition(|b| *b != 0).map(|p| p + 1).unwrap_or(0);
    match std::str::from_utf8(&memo[..end]) {
        Ok(t) if !t.chars().any(|c| c.is_control() && c != '\n') => t.to_string(),
        _ => format!(
            "0x{}",
            memo[..end].iter().map(|b| format!("{b:02x}")).collect::<String>()
        ),
    }
}

/// Blocks that have been read but not yet applied: the compact hits say
/// which full transactions to fetch, and the blocks wait for them.
struct Pending {
    blocks: Vec<CompactBlock>,
    hits: Vec<Hit>,
    /// Distinct txids with a hit, in block order.
    wanted: Vec<[u8; 32]>,
    fetched: Vec<Option<Vec<u8>>>,
    /// The blocks came with their PQ side (`BLOCKS_PQ`), in step with the
    /// PQ scan: applying them advances it too.
    pq: bool,
}

/// The post-quantum side of the wallet: what the Bonsai address holds.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
struct PqState {
    /// The last height scanned for PQ outputs; `None` before the first.
    synced_to: Option<u64>,
    /// Unspent coins paying this wallet's commitment.
    coins: Vec<Coin>,
    /// Coins a broadcast shield spends, and the height it expires after:
    /// back to `coins` if no block has spent them by then.
    pending: Vec<(Coin, u64)>,
}

impl PqState {
    fn encode(&self) -> Vec<u8> {
        let mut o = PQ_MAGIC.to_vec();
        o.extend_from_slice(&self.synced_to.map_or(u64::MAX, |h| h).to_le_bytes());
        let coin = |o: &mut Vec<u8>, c: &Coin| {
            o.extend_from_slice(&c.txid);
            o.extend_from_slice(&c.index.to_le_bytes());
            o.extend_from_slice(&c.value.to_le_bytes());
            o.extend_from_slice(&c.height.to_le_bytes());
        };
        o.extend_from_slice(&(self.coins.len() as u32).to_le_bytes());
        self.coins.iter().for_each(|c| coin(&mut o, c));
        o.extend_from_slice(&(self.pending.len() as u32).to_le_bytes());
        for (c, expiry) in &self.pending {
            coin(&mut o, c);
            o.extend_from_slice(&expiry.to_le_bytes());
        }
        o
    }

    fn decode(b: &[u8]) -> Option<PqState> {
        struct Rd<'a>(&'a [u8], usize);
        impl<'a> Rd<'a> {
            fn take(&mut self, n: usize) -> Option<&'a [u8]> {
                let s = self.0.get(self.1..self.1 + n)?;
                self.1 += n;
                Some(s)
            }
            fn u32(&mut self) -> Option<u32> {
                Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
            }
            fn u64(&mut self) -> Option<u64> {
                Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
            }
            fn coin(&mut self) -> Option<Coin> {
                Some(Coin { txid: self.take(32)?.try_into().ok()?, index: self.u32()?, value: self.u64()?, height: self.u64()? })
            }
        }
        let mut r = Rd(b, 0);
        if r.take(4)? != PQ_MAGIC {
            return None;
        }
        let synced = r.u64()?;
        let coins = (0..r.u32()?).map(|_| r.coin()).collect::<Option<Vec<_>>>()?;
        let pending = (0..r.u32()?).map(|_| Some((r.coin()?, r.u64()?))).collect::<Option<Vec<_>>>()?;
        Some(PqState { synced_to: (synced != u64::MAX).then_some(synced), coins, pending })
    }
}

pub struct Wallet {
    network: Network,
    sk: SpendingKey,
    fvk: FullViewingKey,
    keys: VaultKeys,
    ivk: PreparedIncomingViewingKey,
    birthday: u64,
    orchard: Option<NoteStore>,
    ironwood: Option<NoteStore>,
    pending: Option<Pending>,
    /// The notes the last built transaction spends, until it is broadcast.
    unsent: Option<(ValuePool, Vec<HeldNote>)>,
    /// Building a proving key takes seconds; keep the ones built.
    proving: Vec<(BundleVersion, ProvingKey)>,
    /// The transparent receiver, when the page has its key.
    transparent: Option<Receiver>,
    /// The outputs the last UTXOS reply listed, less those already being
    /// shielded: exactly what [`Self::build_shield`] sweeps.
    utxos: Vec<Utxo>,
    /// The Bonsai key, when the page has it.
    bonsai: Option<BonsaiKey>,
    pq: PqState,
    /// The coins the last built PQ shield spends and its expiry height,
    /// until it is broadcast.
    unsent_pq: Option<(Vec<Coin>, u64)>,
    /// Whether the last [`Self::blocks_request`] asked for the PQ side.
    asked_pq: bool,
}

impl Wallet {
    pub fn new(spending_key: [u8; 32], network: Network) -> Result<Wallet, String> {
        let sk = Option::<SpendingKey>::from(SpendingKey::from_bytes(spending_key))
            .ok_or("not a valid spending key")?;
        let fvk = FullViewingKey::from(&sk);
        Ok(Wallet {
            network,
            keys: VaultKeys::from_full_viewing_key(fvk.clone()),
            ivk: PreparedIncomingViewingKey::new(&fvk.to_ivk(Scope::External)),
            sk,
            fvk,
            birthday: 0,
            orchard: None,
            ironwood: None,
            pending: None,
            unsent: None,
            proving: Vec::new(),
            transparent: None,
            utxos: Vec::new(),
            bonsai: None,
            pq: PqState::default(),
            unsent_pq: None,
            asked_pq: false,
        })
    }

    /// Give the wallet its Bonsai key (from [`bonsai_key_from_phrase`]).
    /// Building it hashes a few hundred thousand times.
    pub fn set_bonsai(&mut self, secret: [u8; 60]) {
        self.bonsai = Some(BonsaiKey::from_secret(&secret));
    }

    /// The post-quantum address (`tu1…`), when there is a key.
    pub fn bonsai_address(&self) -> Option<String> {
        self.bonsai.as_ref().map(|k| k.address(self.network.network_type()))
    }

    /// Where the PQ scan starts: NU8, or the birthday if later. Nothing
    /// before NU8 can hold a PQ output.
    fn pq_start(&self) -> u64 {
        let nu8 = self.network.activation_height(NetworkUpgrade::Nu8).map_or(u64::MAX, u64::from);
        nu8.max(self.birthday)
    }

    /// The next height the PQ scan needs.
    pub fn pq_next(&self) -> u64 {
        self.pq.synced_to.map_or_else(|| self.pq_start(), |h| (h + 1).max(self.pq_start()))
    }

    /// A BLOCKS request for the sync: `BLOCKS_PQ` when the wallet has a
    /// Bonsai key, its PQ scan is at `from` (so both advance together) and
    /// `pq_allowed` (the server serves it).
    pub fn blocks_request(&mut self, from: u64, count: u32, pq_allowed: bool) -> Vec<u8> {
        self.asked_pq = pq_allowed && self.bonsai.is_some() && self.pq_next() == from;
        if self.asked_pq {
            request::blocks_pq(from, count)
        } else {
            request::blocks(from, count)
        }
    }

    /// A `BLOCKS_PQ` request for the PQ scan to catch up with the note scan
    /// (a key added to a wallet already synced), or `None` when it has.
    pub fn pq_catch_up_request(&self, count: u32) -> Option<Vec<u8>> {
        self.bonsai.as_ref()?;
        let to = self.synced_to()?;
        let from = self.pq_next();
        (from <= to).then(|| request::blocks_pq(from, count.min((to - from + 1) as u32)))
    }

    /// Read a `BLOCKS_PQ` reply for the catch-up: only the PQ side is used,
    /// and nothing past the note scan.
    pub fn take_pq_blocks(&mut self, body: &[u8]) -> Result<Vec<Event>, String> {
        let to = self.synced_to().ok_or("the wallet has no scan state yet")?;
        let (blocks, all_pq) = decode::blocks_with_pq(body).map_err(|e| e.to_string())?;
        if !all_pq {
            return Err("the block server sent blocks without their post-quantum side".into());
        }
        let mut events = Vec::new();
        for b in blocks.iter().filter(|b| b.height <= to) {
            if b.height != self.pq_next() {
                return Err(format!("the server sent block {} where {} was expected", b.height, self.pq_next()));
            }
            self.scan_pq(b, &mut events);
        }
        Ok(events)
    }

    /// One block's PQ side: coins to this wallet's commitment arrive, spent
    /// ones leave, and a shield that expired unmined gives its coins back.
    fn scan_pq(&mut self, block: &CompactBlock, events: &mut Vec<Event>) {
        let Some(key) = &self.bonsai else { return };
        let mine = key.commitment();
        let st = &mut self.pq;
        for t in &block.pq {
            for o in &t.outputs {
                if o.format == pq::FORMAT_0 && o.scheme == pq::SCHEME_BONSAI && o.commitment == mine {
                    let c = Coin { txid: t.txid, index: o.index, value: o.value, height: block.height };
                    if !st.coins.contains(&c) && !st.pending.iter().any(|(p, _)| p.txid == c.txid && p.index == c.index) {
                        st.coins.push(c);
                        events.push(Event::PqReceived { zatoshi: c.value, height: block.height, txid: t.txid });
                    }
                }
            }
            for s in &t.spends {
                let is = |c: &Coin| c.txid[..] == s[..32] && c.index.to_le_bytes()[..] == s[32..];
                if let Some(i) = st.coins.iter().position(is) {
                    let c = st.coins.remove(i);
                    events.push(Event::PqSpent { zatoshi: c.value, height: block.height, txid: t.txid });
                }
                if let Some(i) = st.pending.iter().position(|(c, _)| is(c)) {
                    let (c, _) = st.pending.remove(i);
                    events.push(Event::PqSpent { zatoshi: c.value, height: block.height, txid: t.txid });
                }
            }
        }
        let (expired, live): (Vec<_>, Vec<_>) = st.pending.drain(..).partition(|(_, e)| block.height > *e);
        st.pending = live;
        st.coins.extend(expired.into_iter().map(|(c, _)| c));
        st.synced_to = Some(block.height);
    }

    /// What the Bonsai address holds: `{address, total, count, pending,
    /// fee, net, coins}` in zatoshi; `fee` and `net` are what shielding it
    /// all would cost and land.
    pub fn pq_view(&self) -> Value {
        let plan = pq::plan_shield(&self.pq.coins);
        json!({
            "address": self.bonsai_address(),
            "total": plan.total,
            "count": plan.count,
            "pending": self.pq.pending.iter().map(|(c, _)| c.value).sum::<u64>(),
            "fee": if plan.count == 0 { 0 } else { plan.fee },
            "net": if plan.count == 0 { 0 } else { plan.net },
            "scannedTo": self.pq.synced_to,
            "coins": self.pq.coins.iter().map(|c| json!({"outpoint": format!("{}:{}", txid_hex(&c.txid), c.index), "value": c.value, "height": c.height})).collect::<Vec<_>>(),
        })
    }

    /// Build, prove and sign the shield of every Bonsai coin into one
    /// Ironwood note of this wallet. Nothing changes until
    /// [`Self::confirm_sent`].
    pub fn build_pq_shield(&mut self, tip: u64, branch: u32) -> Result<Vec<u8>, String> {
        let key = self.bonsai.as_ref().ok_or(NO_BONSAI)?;
        if self.pq.coins.is_empty() {
            return Err("nothing on the post-quantum address to shield".into());
        }
        let env = Envelope::next(self.network, tip, branch).map_err(|e| e.to_string())?;
        let version = env.bundle_version_for(ValuePool::Ironwood).map_err(|e| e.to_string())?;
        let _ = key;
        let coins = self.pq.coins.clone();
        let to = self.fvk.address_at(0u32, Scope::External);
        let ovk = Some(self.fvk.to_ovk(Scope::External));
        let ask = SpendAuthorizingKey::from(&self.sk);
        let at = self.proving_index(version);
        let key = self.bonsai.as_ref().ok_or(NO_BONSAI)?;
        let sealed = pq::shield(
            key,
            &coins,
            to,
            &self.fvk,
            &ask,
            ovk,
            version,
            &self.proving[at].1,
            &env,
            rand::rngs::OsRng,
        )
        .map_err(|e| format!("cannot shield: {e}"))?;
        self.unsent_pq = Some((coins, u64::from(u32::from(env.expiry))));
        Ok(sealed.bytes)
    }

    /// Give the wallet its transparent key (from [`transparent_key_from_phrase`]).
    pub fn set_transparent(&mut self, secret: [u8; 32]) -> Result<(), String> {
        self.transparent = Some(Receiver::from_secret(secret).ok_or("not a valid transparent key")?);
        self.utxos.clear();
        Ok(())
    }

    /// The transparent address (`t1…`, or `tm…` on testnet), when there is a key.
    pub fn transparent_address(&self) -> Option<String> {
        self.transparent
            .as_ref()
            .map(|r| r.encoded(self.network.network_type()))
    }

    /// A UTXOS request for this wallet's transparent address. The one request
    /// that names an address (`lightd` explains the cost); it names only this
    /// public one, never the shielded address or a key.
    pub fn utxos_request(&self) -> Result<Vec<u8>, String> {
        Ok(request::utxos(&self.transparent_address().ok_or(NO_TRANSPARENT)?))
    }

    /// Read a UTXOS body. `exclude` lists outpoints (`txid:index`, txid as
    /// explorers show it) a shield already spent that the chain has not mined
    /// yet, so they are neither shown nor swept twice. Returns what is there
    /// and what sweeping it would land, from `transparent::plan`.
    pub fn take_utxos(&mut self, body: &[u8], exclude: &[String]) -> Result<Value, String> {
        self.transparent.as_ref().ok_or(NO_TRANSPARENT)?;
        let mut list = decode::utxos(body).map_err(|e| e.to_string())?;
        list.retain(|u| !exclude.contains(&outpoint(u)));
        let plan = transparent::plan(&list);
        let out = json!({
            "address": self.transparent_address(),
            "total": plan.total,
            "fee": if list.is_empty() { 0 } else { plan.fee },
            "net": if list.is_empty() { 0 } else { plan.net },
            "count": plan.count,
            "utxos": list.iter().map(|u| json!({"outpoint": outpoint(u), "value": u.value, "height": u.height})).collect::<Vec<_>>(),
        });
        self.utxos = list;
        Ok(out)
    }

    /// Build, prove and sign the sweep of every output [`Self::take_utxos`]
    /// last read into one shielded note at this wallet's own address. Slow,
    /// like a payment. Nothing in the note stores changes: the note arrives
    /// through the next sync like any other.
    ///
    /// Into **Ironwood** whenever the branch has it: from NU6.3 the Orchard
    /// value balance cannot go negative, so value cannot enter Orchard at all
    /// and the network refuses a t→Orchard sweep (DECISIONS §45.6). Orchard
    /// is used only under a branch that predates Ironwood.
    pub fn build_shield(&mut self, tip: u64, branch: u32) -> Result<Vec<u8>, String> {
        let receiver = self.transparent.as_ref().ok_or(NO_TRANSPARENT)?;
        if self.utxos.is_empty() {
            return Err("nothing on the transparent address to shield".into());
        }
        let env = Envelope::next(self.network, tip, branch).map_err(|e| e.to_string())?;
        let version = env
            .bundle_version_for(ValuePool::Ironwood)
            .or_else(|_| env.bundle_version_for(ValuePool::Orchard))
            .map_err(|e| e.to_string())?;
        let to = self.fvk.address_at(0u32, Scope::External);
        let ovk = Some(self.fvk.to_ovk(Scope::External));
        let sealed = transparent::shield(
            &[receiver],
            &self.utxos,
            to,
            &self.fvk,
            &SpendAuthorizingKey::from(&self.sk),
            ovk,
            version,
            &env,
            rand::rngs::OsRng,
        )
        .map_err(|e| format!("cannot shield: {e}"))?;
        Ok(sealed.bytes)
    }

    pub fn network(&self) -> Network {
        self.network
    }

    /// The unified address, encoded for this wallet's network.
    pub fn address(&self) -> String {
        self.keys.address(0, self.network.network_type())
    }

    pub fn has_state(&self) -> bool {
        self.orchard.is_some() && self.ironwood.is_some()
    }

    pub fn birthday(&self) -> u64 {
        self.birthday
    }

    fn stores(&self) -> Result<(&NoteStore, &NoteStore), String> {
        match (&self.orchard, &self.ironwood) {
            (Some(o), Some(i)) => Ok((o, i)),
            _ => Err("the wallet has no scan state yet".into()),
        }
    }

    fn store_mut(&mut self, pool: ValuePool) -> Result<&mut NoteStore, String> {
        match pool {
            ValuePool::Orchard => self.orchard.as_mut(),
            ValuePool::Ironwood => self.ironwood.as_mut(),
        }
        .ok_or_else(|| "the wallet has no scan state yet".into())
    }

    /// Fresh trees, from the server's tree states at `birthday - 1` (the
    /// bodies of two TREESTATE replies, Orchard then Ironwood).
    pub fn seed(&mut self, birthday: u64, orchard: &[u8], ironwood: &[u8]) -> Result<(), String> {
        let at = birthday.saturating_sub(1);
        let tree = |body: &[u8]| -> Result<NoteStore, String> {
            let (root, frontier) = decode::tree_state(body).map_err(|e| e.to_string())?;
            if frontier.is_empty() {
                // The pool is not active yet: its tree starts empty.
                return Ok(NoteStore::empty_at(at));
            }
            let store = NoteStore::from_frontier(&frontier, at).map_err(|e| format!("{e:?}"))?;
            if store.root_bytes() != Some(root) {
                return Err("the seeded tree does not match the server's root".into());
            }
            Ok(store)
        };
        let o = tree(orchard)?;
        let i = tree(ironwood)?;
        self.birthday = birthday;
        self.orchard = Some(o);
        self.ironwood = Some(i);
        self.pending = None;
        Ok(())
    }

    pub fn synced_to(&self) -> Option<u64> {
        let (o, i) = self.stores().ok()?;
        Some(o.synced_to()?.min(i.synced_to()?))
    }

    /// The first height the next sync asks for.
    pub fn next_height(&self) -> u64 {
        self.synced_to().map(|h| h + 1).unwrap_or(self.birthday)
    }

    /// (orchard, ironwood, in flight) in zatoshi.
    pub fn balance(&self) -> (u64, u64, u64) {
        match self.stores() {
            Ok((o, i)) => (
                o.balance(),
                i.balance(),
                o.in_flight_balance() + i.in_flight_balance(),
            ),
            Err(_) => (0, 0, 0),
        }
    }

    pub fn notes(&self) -> Vec<Value> {
        let mut out = Vec::new();
        if let Ok((o, i)) = self.stores() {
            for (pool, s) in [(ValuePool::Ironwood, i), (ValuePool::Orchard, o)] {
                for h in s.held() {
                    out.push(json!({"pool": pool_name(pool), "zatoshi": h.value(),
                                    "height": h.height, "txid": txid_hex(&h.txid)}));
                }
            }
        }
        out.sort_by_key(|n| std::cmp::Reverse(n["height"].as_u64().unwrap_or(0)));
        out
    }

    pub fn encode_state(&self) -> Result<Vec<u8>, String> {
        let (o, i) = self.stores()?;
        let mut out = STATE_MAGIC.to_vec();
        out.push(if self.network == Network::MainNetwork {
            NET_MAINNET
        } else {
            NET_TESTNET
        });
        out.extend_from_slice(&self.birthday.to_le_bytes());
        for s in [o, i] {
            let enc = s.encode();
            out.extend_from_slice(&(enc.len() as u32).to_le_bytes());
            out.extend_from_slice(&enc);
        }
        // The PQ side after the desktop's format, which ignores what follows.
        out.extend_from_slice(&self.pq.encode());
        Ok(out)
    }

    pub fn load_state(&mut self, b: &[u8]) -> Result<(), String> {
        let bad = || "not a Nap wallet state".to_string();
        if b.get(..8).ok_or_else(bad)? != STATE_MAGIC {
            return Err(bad());
        }
        let net = *b.get(8).ok_or_else(bad)?;
        let want = if self.network == Network::MainNetwork {
            NET_MAINNET
        } else {
            NET_TESTNET
        };
        if net != want {
            return Err("that state belongs to the other network".into());
        }
        let birthday = u64::from_le_bytes(b.get(9..17).ok_or_else(bad)?.try_into().map_err(|_| bad())?);
        let mut at = 17;
        let mut read = || -> Result<NoteStore, String> {
            let n = u32::from_le_bytes(b.get(at..at + 4).ok_or_else(bad)?.try_into().map_err(|_| bad())?)
                as usize;
            at += 4;
            let s = NoteStore::decode(b.get(at..at + n).ok_or_else(bad)?).ok_or_else(bad)?;
            at += n;
            Ok(s)
        };
        let o = read()?;
        let i = read()?;
        // Absent from a state written before it (or by the desktop): the PQ
        // scan starts over from NU8, which costs a catch-up, not coins.
        let pq = b.get(at..).and_then(PqState::decode).unwrap_or_default();
        self.birthday = birthday;
        self.orchard = Some(o);
        self.ironwood = Some(i);
        self.pq = pq;
        self.pending = None;
        Ok(())
    }

    /// Read a BLOCKS reply body. Blocks must start at [`Self::next_height`]
    /// and run in order; anything past `to` is left for later. Returns how
    /// many full transactions to fetch before [`Self::apply`].
    pub fn take_blocks(&mut self, body: &[u8], to: u64) -> Result<usize, String> {
        self.stores()?;
        let (mut blocks, all_pq) = decode::blocks_with_pq(body).map_err(|e| e.to_string())?;
        blocks.retain(|b| b.height <= to);
        let mut expect = self.next_height();
        for b in &blocks {
            if b.height != expect {
                return Err(format!(
                    "the server sent block {} where {} was expected",
                    b.height, expect
                ));
            }
            expect += 1;
        }
        let mut hits = Vec::new();
        let mut wanted: Vec<[u8; 32]> = Vec::new();
        for b in &blocks {
            let found = compact::scan(b, &self.ivk);
            for h in &found {
                if !wanted.contains(&h.txid) {
                    wanted.push(h.txid);
                }
            }
            hits.extend(found.into_iter().map(|h| (b.height, h)));
        }
        let n = wanted.len();
        // The PQ side rides along only when it was asked for in step.
        let pq = self.asked_pq && all_pq && blocks.first().is_none_or(|b| b.height == self.pq_next());
        self.pending = Some(Pending {
            blocks,
            hits: hits.into_iter().map(|(_, h)| h).collect(),
            fetched: vec![None; n],
            wanted,
            pq,
        });
        Ok(n)
    }

    /// The txid (internal byte order) of the `i`th transaction to fetch.
    pub fn wanted(&self, i: usize) -> Option<[u8; 32]> {
        self.pending.as_ref()?.wanted.get(i).copied()
    }

    /// A TX reply body, for the `i`th wanted transaction.
    pub fn give_transaction(&mut self, i: usize, body: &[u8]) -> Result<(), String> {
        let raw = decode::transaction(body).map_err(|e| e.to_string())?;
        let p = self.pending.as_mut().ok_or("no blocks are waiting")?;
        *p.fetched.get_mut(i).ok_or("no such transaction was asked for")? = Some(raw);
        Ok(())
    }

    /// Apply the waiting blocks: trees, received notes, spends. The desktop
    /// wallet's `scan_block`, block by block.
    pub fn apply(&mut self) -> Result<Vec<Event>, String> {
        let p = self.pending.take().ok_or("no blocks are waiting")?;
        if p.fetched.iter().any(Option::is_none) {
            let missing = p.fetched.iter().filter(|f| f.is_none()).count();
            self.pending = Some(p);
            return Err(format!("{missing} transaction(s) still to fetch"));
        }
        let fvk = self.fvk.clone();
        let mut events = Vec::new();
        for block in &p.blocks {
            let (mut o, mut i) = (
                self.orchard.take().ok_or("no scan state")?,
                self.ironwood.take().ok_or("no scan state")?,
            );
            let r = scan_block(&self.keys, &fvk, block, &p, &mut o, &mut i, &mut events);
            self.orchard = Some(o);
            self.ironwood = Some(i);
            r?;
            if p.pq {
                self.scan_pq(block, &mut events);
            }
        }
        Ok(events)
    }

    fn proving_key(&mut self, version: BundleVersion) -> &ProvingKey {
        let at = self.proving_index(version);
        &self.proving[at].1
    }

    /// Where the proving key for `version` is kept, building it the first time.
    fn proving_index(&mut self, version: BundleVersion) -> usize {
        if let Some(i) = self.proving.iter().position(|(v, _)| *v == version) {
            return i;
        }
        self.proving.push((version, payout::proving_key(version)));
        self.proving.len() - 1
    }

    /// Build, prove and sign one payment on a chain whose tip is `tip`, where
    /// the server says the next block is under consensus branch `branch`.
    /// Refuses when this build would sign for another branch — a network
    /// upgrade it predates. Returns the raw transaction; nothing is spent in
    /// the store until [`Self::confirm_sent`] says the server took it.
    pub fn build_payment(
        &mut self,
        to: &str,
        zatoshi: u64,
        memo: &str,
        tip: u64,
        branch: u32,
    ) -> Result<Vec<u8>, String> {
        // Building anything else drops a shield built and not sent.
        self.unsent_pq = None;
        let to = match payout::parse_destination(to.trim(), self.network) {
            Some(d) => d,
            None => match pq::parse_receiver(to, self.network.network_type()) {
                // ZIP 273: beside an Orchard receiver, pay that one (private now).
                Some(pq::Receiver::Orchard(bytes)) => Destination::Shielded(
                    Option::from(orchard::Address::from_raw_address_bytes(&bytes))
                        .ok_or("the address's Orchard receiver is not valid")?,
                ),
                Some(pq::Receiver::Pq { scheme, commitment }) => {
                    if !memo.is_empty() {
                        return Err("a post-quantum address is transparent: it cannot carry a memo".into());
                    }
                    return self.build_pq_payment(scheme, commitment, zatoshi, tip, branch);
                }
                None => {
                    return Err(format!(
                        "not a {} address",
                        if self.network == Network::MainNetwork { "mainnet" } else { "testnet" }
                    ))
                }
            },
        };
        if zatoshi == 0 {
            return Err("amount is zero".into());
        }
        if memo.len() > 512 {
            return Err("memo longer than 512 bytes".into());
        }
        let mut field = [0u8; 512];
        field[..memo.len()].copy_from_slice(memo.as_bytes());
        if memo.is_empty() {
            field[0] = 0xF6;
        }
        let mut payment = Payment::new(to, zatoshi);
        payment.memo = field;
        let env = Envelope::next(self.network, tip, branch).map_err(|e| e.to_string())?;
        let change_to = self.fvk.address_at(0u32, Scope::External);
        let ovk = Some(self.fvk.to_ovk(Scope::External));
        let mut built = None;
        for pool in [ValuePool::Ironwood, ValuePool::Orchard] {
            let Ok(version) = env.bundle_version_for(pool) else {
                continue;
            };
            if matches!(to, Destination::Shielded(_)) && !version.default_flags().cross_address_enabled()
            {
                continue; // Orchard cannot pay a shielded address (NU6.3)
            }
            let store = match pool {
                ValuePool::Orchard => self.orchard.as_ref(),
                ValuePool::Ironwood => self.ironwood.as_ref(),
            }
            .ok_or("the wallet has no scan state yet")?;
            match payout::build(
                store,
                &self.fvk,
                ovk.clone(),
                &[payment.clone()],
                change_to,
                version,
                rand::rngs::OsRng,
            ) {
                Ok(p) => {
                    built = Some((p, version, pool));
                    break;
                }
                Err(payout::PayoutError::Notes(_)) => continue,
                Err(e) => return Err(format!("cannot build: {e}")),
            }
        }
        let Some((mut p, version, pool)) = built else {
            let (o, i, _) = self.balance();
            return Err(format!(
                "no pool can cover {zatoshi} zat (Ironwood {i} zat, Orchard {o} zat; a shielded recipient needs Ironwood)"
            ));
        };
        let sighash = p.sighash(&env).map_err(|e| e.to_string())?;
        p.finalize_io(sighash, rand::rngs::OsRng).map_err(|e| e.to_string())?;
        let pk = self.proving_key(version);
        p.prove(pk, rand::rngs::OsRng).map_err(|e| e.to_string())?;
        let ask = SpendAuthorizingKey::from(&self.sk);
        if payout::sign_with_key(&mut p, sighash, &ask, rand::rngs::OsRng) == 0 {
            return Err("nothing was signed".into());
        }
        let sealed = p.extract(sighash, &env, rand::rngs::OsRng).map_err(|e| e.to_string())?;
        self.unsent = Some((pool, sealed.spent));
        Ok(sealed.bytes)
    }

    /// A payment to a post-quantum receiver: a v7 transaction from Ironwood
    /// notes, change back to Ironwood.
    fn build_pq_payment(
        &mut self,
        scheme: u8,
        commitment: [u8; 32],
        zatoshi: u64,
        tip: u64,
        branch: u32,
    ) -> Result<Vec<u8>, String> {
        let env = Envelope::next(self.network, tip, branch).map_err(|e| e.to_string())?;
        let version = env
            .bundle_version_for(ValuePool::Ironwood)
            .map_err(|_| "post-quantum addresses can be paid only once NU8 is active".to_string())?;
        if u32::from(env.branch) != payout::NU8_BRANCH_ID {
            return Err("post-quantum addresses can be paid only once NU8 is active".into());
        }
        let at = self.proving_index(version);
        let store = self.ironwood.as_ref().ok_or("the wallet has no scan state yet")?;
        let sealed = pq::pay(
            store,
            &self.fvk,
            &SpendAuthorizingKey::from(&self.sk),
            Some(self.fvk.to_ovk(Scope::External)),
            scheme,
            commitment,
            zatoshi,
            self.fvk.address_at(0u32, Scope::External),
            version,
            &self.proving[at].1,
            &env,
            rand::rngs::OsRng,
        )
        .map_err(|e| match e {
            payout::PayoutError::Notes(_) => {
                let (_, i, _) = self.balance();
                format!("Ironwood holds {i} zat; a post-quantum payment is paid from Ironwood")
            }
            e => format!("cannot build: {e}"),
        })?;
        self.unsent = Some((ValuePool::Ironwood, sealed.spent));
        Ok(sealed.bytes)
    }

    /// The server accepted the last built transaction: its notes leave the
    /// store now, and the next sync confirms it from their nullifiers.
    pub fn confirm_sent(&mut self) -> Result<(), String> {
        if let Some((coins, expiry)) = self.unsent_pq.take() {
            self.pq.coins.retain(|c| !coins.contains(c));
            self.pq.pending.extend(coins.into_iter().map(|c| (c, expiry)));
            return Ok(());
        }
        let (pool, spent) = self.unsent.take().ok_or("nothing is waiting to be sent")?;
        let store = self.store_mut(pool)?;
        for n in &spent {
            store.spend(n.position);
        }
        Ok(())
    }
}

fn scan_block(
    keys: &VaultKeys,
    fvk: &FullViewingKey,
    block: &CompactBlock,
    p: &Pending,
    o: &mut NoteStore,
    i: &mut NoteStore,
    events: &mut Vec<Event>,
) -> Result<(), String> {
    o.begin_block(block.height);
    i.begin_block(block.height);
    for t in &block.txs {
        let hit_here = p.hits.iter().any(|h| h.txid == t.txid && h.tx_index == t.index);
        // The full transaction, only when something in it is ours: that is
        // what turns a compact hit into a spendable note with its memo.
        let full = if hit_here {
            let at = p.wanted.iter().position(|w| *w == t.txid).ok_or("a hit was not fetched")?;
            let raw = p.fetched[at].as_ref().ok_or("a hit was not fetched")?;
            keys.scan_actions_lenient(raw, t.txid, block.height).ok()
        } else {
            None
        };
        let mut ours = full
            .as_ref()
            .map(|s| s.actions.iter().filter(|a| a.ours.is_some()))
            .into_iter()
            .flatten();
        for (pool, list) in [(ValuePool::Orchard, &t.orchard), (ValuePool::Ironwood, &t.ironwood)] {
            let store: &mut NoteStore = match pool {
                ValuePool::Orchard => o,
                ValuePool::Ironwood => i,
            };
            for out in list {
                let act = out.to_action().ok_or("malformed output in a compact block")?;
                if let Some(spent) = store.spend_nullifier(&act.nullifier(), fvk) {
                    events.push(Event::Spent {
                        pool,
                        zatoshi: spent.value(),
                        height: block.height,
                        txid: t.txid,
                    });
                }
                let mine = p.hits.iter().any(|h| {
                    h.txid == t.txid && h.tx_index == t.index && h.pool == pool && h.cmx == out.cmx
                });
                let pos = store.append(&act.cmx(), mine);
                if mine {
                    let a = ours
                        .find(|a| a.pool == pool && a.cmx == act.cmx())
                        .ok_or("a compact hit did not decrypt in the full transaction")?;
                    if let (Some(note), Some(pos)) = (a.ours, pos) {
                        events.push(Event::Received {
                            pool,
                            zatoshi: note.value().inner(),
                            height: block.height,
                            txid: t.txid,
                            memo: a.memo.as_deref().map(memo_text).unwrap_or_default(),
                        });
                        store.hold(note, pos, block.height, t.txid);
                    }
                }
            }
        }
    }
    o.finish_block(block.height);
    i.finish_block(block.height);
    Ok(())
}

/// Strip a reply's status byte, or read the server's refusal.
pub fn reply_body(reply: &[u8]) -> Result<Vec<u8>, String> {
    unwrap_reply(reply).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORDS: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art";

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// The vectors `zynzapd::wallet` pins for the same phrase. If these
    /// drift, the browser shows an empty wallet to someone whose ZEC is
    /// sitting at the address their desktop Nap gave out.
    #[test]
    fn the_browser_derives_the_desktop_spending_keys() {
        assert_eq!(
            hex(&spending_key_from_phrase(WORDS, "", Network::MainNetwork, 0).unwrap()),
            "ba36a915cf195348f4f8bcd584e2635735778190071db2f2af78d80b44a97bcb"
        );
        assert_eq!(
            hex(&spending_key_from_phrase(WORDS, "", Network::TestNetwork, 0).unwrap()),
            "13548ce4ac2ec6cc6b93a8f66f50ddce51e9e156cc084d3cef279873446f1b1b"
        );
    }

    /// The transparent key is BIP-44 `m/44'/coin'/0'/0/0` of the BIP-39 seed:
    /// the same receiver `zyn_custody::transparent::Receiver::derive` gives
    /// desktop Nap for these words. The addresses are pinned so a change to
    /// either side shows here; `tests/zec.test.mjs` checks the same two
    /// against an independent BIP-32 implementation.
    #[test]
    fn the_transparent_key_is_bip44_account_zero_index_zero() {
        let seed = bip39::Mnemonic::parse_in(bip39::Language::English, WORDS).unwrap().to_seed("");
        for (net, addr) in [
            (Network::MainNetwork, MAIN_T),
            (Network::TestNetwork, TEST_T),
        ] {
            let k = transparent_key_from_phrase(WORDS, "", net, 0).unwrap();
            let derived = Receiver::derive(&net, &seed, 0, 0).unwrap();
            assert_eq!(k, derived.secret().secret_bytes());
            let mut w = Wallet::new(spending_key_from_phrase(WORDS, "", net, 0).unwrap(), net).unwrap();
            assert_eq!(w.transparent_address(), None);
            assert!(w.utxos_request().is_err());
            w.set_transparent(k).unwrap();
            assert_eq!(w.transparent_address().as_deref(), Some(addr));
        }
        assert_ne!(
            transparent_key_from_phrase(WORDS, "", Network::MainNetwork, 1).unwrap(),
            transparent_key_from_phrase(WORDS, "", Network::MainNetwork, 0).unwrap(),
            "account 1 is another address"
        );
    }

    const MAIN_T: &str = "t1dUDJ62ANtmebE8drFg7g2MWYwXHQ6Xu3F";
    const TEST_T: &str = "tmBsTi2xWTjUdEXnuTceL7fecEQKeWaPDJd";

    fn p2pkh(addr: &str, net: Network) -> Vec<u8> {
        let a = payout::transparent_address(addr, net).unwrap();
        let zcash_transparent::address::TransparentAddress::PublicKeyHash(h) = a else { panic!() };
        let mut s = vec![0x76, 0xa9, 0x14];
        s.extend_from_slice(&h);
        s.extend_from_slice(&[0x88, 0xac]);
        s
    }

    fn testnet_wallet() -> Wallet {
        let net = Network::TestNetwork;
        let mut w = Wallet::new(spending_key_from_phrase(WORDS, "", net, 0).unwrap(), net).unwrap();
        w.set_transparent(transparent_key_from_phrase(WORDS, "", net, 0).unwrap()).unwrap();
        let mut empty = vec![0u8; 32];
        empty.extend_from_slice(&0u32.to_le_bytes());
        w.seed(4_380_000, &empty, &empty).unwrap();
        w
    }

    /// What is on the address, less what a shield already spent, and what
    /// sweeping it would land: the fee is ZIP-317's for the inputs plus two
    /// padded shielded actions.
    #[test]
    fn utxos_are_planned_and_a_pending_shield_is_left_out() {
        let mut w = testnet_wallet();
        let script = p2pkh(TEST_T, Network::TestNetwork);
        let u = |i: u8, value| Utxo { txid: [i; 32], index: i as u32, value, height: 4_380_010, script: script.clone() };
        let body = unwrap_reply(&zyn_custody::lightd::reply::utxos(&[u(1, 100_000), u(2, 50_000)])).unwrap();
        let all = w.take_utxos(&body, &[]).unwrap();
        assert_eq!(all["total"], 150_000);
        assert_eq!(all["count"], 2);
        assert_eq!(all["fee"], 20_000);
        assert_eq!(all["net"], 130_000);
        let first = all["utxos"][0]["outpoint"].as_str().unwrap().to_string();
        assert_eq!(first, format!("{}:1", "01".repeat(32)));
        let rest = w.take_utxos(&body, &[first]).unwrap();
        assert_eq!(rest["total"], 50_000);
        assert_eq!(rest["fee"], 15_000);
        let none = w.take_utxos(&unwrap_reply(&zyn_custody::lightd::reply::utxos(&[])).unwrap(), &[]).unwrap();
        assert_eq!((none["total"].as_u64(), none["fee"].as_u64(), none["net"].as_u64()), (Some(0), Some(0), Some(0)));
        const NU6_3: u32 = 0x37a5_165b;
        assert!(w.build_shield(4_380_100, NU6_3).unwrap_err().contains("nothing"));
    }

    /// A real sweep: built, proved and signed into one Ironwood note at the
    /// wallet's own address, with the transparent input spent and the fee
    /// left to the miner. Dust the fee would eat is refused before proving.
    #[test]
    fn a_shield_sweeps_into_ironwood_at_our_own_address() {
        use zcash_primitives::transaction::Transaction;
        let mut w = testnet_wallet();
        let script = p2pkh(TEST_T, Network::TestNetwork);
        const NU6_3: u32 = 0x37a5_165b;
        let dust = Utxo { txid: [3; 32], index: 0, value: 9_000, height: 4_380_010, script: script.clone() };
        w.take_utxos(&unwrap_reply(&zyn_custody::lightd::reply::utxos(&[dust])).unwrap(), &[]).unwrap();
        assert!(w.build_shield(4_380_100, NU6_3).unwrap_err().contains("fee"));

        let coin = Utxo { txid: [4; 32], index: 1, value: 100_000, height: 4_380_010, script };
        w.take_utxos(&unwrap_reply(&zyn_custody::lightd::reply::utxos(&[coin])).unwrap(), &[]).unwrap();
        let raw = w.build_shield(4_380_100, NU6_3).unwrap();
        let tx = Transaction::read(&raw[..], zcash_protocol::consensus::BranchId::try_from(NU6_3).unwrap()).unwrap();
        let t = tx.transparent_bundle().expect("a transparent input");
        assert_eq!(t.vin.len(), 1);
        assert!(t.vout.is_empty(), "nothing stays transparent");
        assert!(tx.orchard_bundle().is_none(), "nothing enters Orchard");
        let iw = tx.ironwood_bundle().expect("an Ironwood bundle");
        assert_eq!(i64::from(*iw.value_balance()), -85_000, "100,000 in, 15,000 fee");
        // The note is ours: our own viewing key decrypts it.
        let scanned = w.keys.scan_actions_lenient(&raw, *tx.txid().as_ref(), 4_380_101).unwrap();
        let mine: u64 = scanned.actions.iter().filter_map(|a| a.ours.as_ref()).map(|n| n.value().inner()).sum();
        assert_eq!(mine, 85_000);
    }

    #[test]
    fn addresses_are_encoded_for_their_network() {
        for (net, prefix) in [(Network::MainNetwork, "u1"), (Network::TestNetwork, "utest1")] {
            let sk = spending_key_from_phrase(WORDS, "", net, 0).unwrap();
            let w = Wallet::new(sk, net).unwrap();
            assert!(w.address().starts_with(prefix), "{}", w.address());
        }
    }

    #[test]
    fn a_state_round_trips_in_the_desktop_format() {
        let sk = spending_key_from_phrase(WORDS, "", Network::TestNetwork, 0).unwrap();
        let mut w = Wallet::new(sk, Network::TestNetwork).unwrap();
        // Two "no tree yet" replies: an all-zero root and an empty frontier.
        let mut empty = vec![0u8; 32];
        empty.extend_from_slice(&0u32.to_le_bytes());
        w.seed(4_380_000, &empty, &empty).unwrap();
        let bytes = w.encode_state().unwrap();
        assert_eq!(&bytes[..8], STATE_MAGIC);
        assert_eq!(bytes[8], NET_TESTNET);
        let mut back = Wallet::new(sk, Network::TestNetwork).unwrap();
        back.load_state(&bytes).unwrap();
        assert_eq!(back.birthday(), 4_380_000);
        assert_eq!(back.synced_to(), Some(4_379_999));
        assert_eq!(back.next_height(), 4_380_000);
        let mut other = Wallet::new(sk, Network::MainNetwork).unwrap();
        assert!(other.load_state(&bytes).unwrap_err().contains("other network"));
    }

    #[test]
    fn blocks_must_start_where_the_wallet_stopped() {
        let sk = spending_key_from_phrase(WORDS, "", Network::TestNetwork, 0).unwrap();
        let mut w = Wallet::new(sk, Network::TestNetwork).unwrap();
        let mut empty = vec![0u8; 32];
        empty.extend_from_slice(&0u32.to_le_bytes());
        w.seed(100, &empty, &empty).unwrap();
        let block = |h: u64| CompactBlock { height: h, hash: [0u8; 32], txs: Vec::new(), pq: Vec::new() }.encode();
        let reply = |hs: &[u64]| {
            let mut b = (hs.len() as u32).to_le_bytes().to_vec();
            for h in hs {
                let e = block(*h);
                b.extend_from_slice(&(e.len() as u32).to_le_bytes());
                b.extend_from_slice(&e);
            }
            b
        };
        assert!(w.take_blocks(&reply(&[101]), 200).unwrap_err().contains("expected"));
        assert_eq!(w.take_blocks(&reply(&[100, 101, 102]), 101).unwrap(), 0);
        assert!(w.apply().unwrap().is_empty());
        assert_eq!(w.synced_to(), Some(101));
        assert_eq!(w.next_height(), 102);
    }

    #[test]
    fn a_payment_needs_an_address_on_this_network_and_money() {
        let sk = spending_key_from_phrase(WORDS, "", Network::TestNetwork, 0).unwrap();
        let mut w = Wallet::new(sk, Network::TestNetwork).unwrap();
        let mut empty = vec![0u8; 32];
        empty.extend_from_slice(&0u32.to_le_bytes());
        w.seed(4_380_000, &empty, &empty).unwrap();
        let main = Wallet::new(spending_key_from_phrase(WORDS, "", Network::MainNetwork, 0).unwrap(), Network::MainNetwork)
            .unwrap()
            .address();
        const NU6_3: u32 = 0x37a5_165b;
        assert!(w.build_payment(&main, 1000, "", 4_380_100, NU6_3).unwrap_err().contains("testnet"));
        let own = w.address();
        assert!(w.build_payment(&own, 0, "", 4_380_100, NU6_3).unwrap_err().contains("zero"));
        assert!(w.build_payment(&own, 1000, "", 4_380_100, NU6_3).unwrap_err().contains("no pool can cover"));
        assert!(w.confirm_sent().is_err());
    }

    #[test]
    fn a_payment_is_not_signed_for_an_upgrade_this_build_does_not_know() {
        let sk = spending_key_from_phrase(WORDS, "", Network::TestNetwork, 0).unwrap();
        let mut w = Wallet::new(sk, Network::TestNetwork).unwrap();
        let mut empty = vec![0u8; 32];
        empty.extend_from_slice(&0u32.to_le_bytes());
        w.seed(4_380_000, &empty, &empty).unwrap();
        let own = w.address();
        let nu7 = w.build_payment(&own, 1000, "", 4_380_100, payout::NU7_BRANCH_ID).unwrap_err();
        assert!(nu7.contains("NU7") && nu7.contains("Nothing was signed"), "{}", nu7);
        let silent = w.build_payment(&own, 1000, "", 4_380_100, 0).unwrap_err();
        assert!(silent.contains("did not say"), "{}", silent);
        assert!(w.confirm_sent().is_err());
    }

    #[test]
    fn a_mainnet_payment_at_nu7s_first_block_is_not_refused_on_the_branch() {
        // Mainnet NU7 at 3,543,405 (DECISIONS §193). An empty wallet still
        // cannot pay, but not because this build predates NU7.
        let sk = spending_key_from_phrase(WORDS, "", Network::MainNetwork, 0).unwrap();
        let mut w = Wallet::new(sk, Network::MainNetwork).unwrap();
        let mut empty = vec![0u8; 32];
        empty.extend_from_slice(&0u32.to_le_bytes());
        w.seed(3_543_300, &empty, &empty).unwrap();
        let own = w.address();
        let e = w.build_payment(&own, 1000, "", 3_543_404, payout::NU7_BRANCH_ID).unwrap_err();
        assert!(!e.contains("NU7") && !e.contains("consensus branch"), "{}", e);
        let early = w.build_payment(&own, 1000, "", 3_543_403, payout::NU7_BRANCH_ID).unwrap_err();
        assert!(early.contains("NU7") && early.contains("Nothing was signed"), "{}", early);
    }

    /// The Bonsai key is ZIP 333's for these words, per network, and its
    /// address is a post-quantum-only Unified Address that parses back to it.
    #[test]
    fn the_bonsai_key_and_address_follow_zip_333() {
        let main = bonsai_key_from_phrase(WORDS, "", Network::MainNetwork, 0).unwrap();
        let test = bonsai_key_from_phrase(WORDS, "", Network::TestNetwork, 0).unwrap();
        assert_ne!(main, test, "the coin type is in the path");
        let seed = bip39::Mnemonic::parse_in(bip39::Language::English, WORDS).unwrap().to_seed("");
        assert_eq!(main, pq::derive_secret(&seed, zcash_protocol::consensus::NetworkType::Main, 0, 0).unwrap());
        let sk = spending_key_from_phrase(WORDS, "", Network::MainNetwork, 0).unwrap();
        let mut w = Wallet::new(sk, Network::MainNetwork).unwrap();
        assert_eq!(w.bonsai_address(), None);
        w.set_bonsai(main);
        let a = w.bonsai_address().unwrap();
        assert!(a.starts_with("tu1"), "{a}");
        let key = BonsaiKey::from_secret(&main);
        assert_eq!(
            pq::parse_receiver(&a, zcash_protocol::consensus::NetworkType::Main),
            Some(pq::Receiver::Pq { scheme: 1, commitment: key.commitment() })
        );
    }

    /// Coins to the Bonsai commitment arrive through BLOCKS_PQ — in step with
    /// the note scan or catching up — leave when spent, wait while a shield
    /// is in flight, come back if it expires unmined, and survive a save.
    #[test]
    fn bonsai_coins_are_scanned_spent_and_kept() {
        use zyn_custody::compact::{PqOut, PqTx};
        let sk = spending_key_from_phrase(WORDS, "", Network::TestNetwork, 0).unwrap();
        let secret = bonsai_key_from_phrase(WORDS, "", Network::TestNetwork, 0).unwrap();
        let mine = BonsaiKey::from_secret(&secret).commitment();
        let nu8 = u64::from(Network::TestNetwork.activation_height(NetworkUpgrade::Nu8).unwrap());
        let mut w = Wallet::new(sk, Network::TestNetwork).unwrap();
        let mut empty = vec![0u8; 32];
        empty.extend_from_slice(&0u32.to_le_bytes());
        w.seed(nu8 + 10, &empty, &empty).unwrap();
        let out = |index: u32, value: u64, commitment: [u8; 32]| PqOut { index, value, format: 0, scheme: 1, commitment };
        let block = |h: u64, pq: Vec<PqTx>| CompactBlock { height: h, hash: [0u8; 32], txs: Vec::new(), pq };
        let reply = |bs: &[CompactBlock]| {
            let mut b = (bs.len() as u32).to_le_bytes().to_vec();
            for x in bs {
                let e = x.encode_pq();
                b.extend_from_slice(&(e.len() as u32).to_le_bytes());
                b.extend_from_slice(&e);
            }
            b
        };

        // No key: plain BLOCKS.
        assert_eq!(w.blocks_request(nu8 + 10, 5, true)[0], zyn_custody::lightd::OP_BLOCKS);
        w.set_bonsai(secret);
        assert_eq!(w.pq_next(), nu8 + 10, "from the birthday when it is past NU8");
        assert_eq!(w.blocks_request(nu8 + 10, 5, true)[0], zyn_custody::lightd::OP_BLOCKS_PQ);
        let paid = PqTx { index: 1, txid: [7; 32], spends: vec![], outputs: vec![out(0, 9, [1; 32]), out(1, 50_000, mine)] };
        assert_eq!(w.take_blocks(&reply(&[block(nu8 + 10, vec![paid])]), nu8 + 10).unwrap(), 0);
        let events = w.apply().unwrap();
        assert_eq!(events, vec![Event::PqReceived { zatoshi: 50_000, height: nu8 + 10, txid: [7; 32] }]);
        let v = w.pq_view();
        assert_eq!((v["total"].as_u64(), v["count"].as_u64(), v["scannedTo"].as_u64()), (Some(50_000), Some(1), Some(nu8 + 10)));
        assert_eq!(v["fee"].as_u64(), Some(12_000));

        // The note scan runs ahead without the PQ side; the catch-up fills it.
        assert_eq!(w.blocks_request(nu8 + 11, 2, true)[0], zyn_custody::lightd::OP_BLOCKS_PQ);
        w.asked_pq = false; // as if an older server had been asked plainly
        w.take_blocks(&reply(&[block(nu8 + 11, vec![]), block(nu8 + 12, vec![])]), nu8 + 12).unwrap();
        w.apply().unwrap();
        assert_eq!(w.pq.synced_to, Some(nu8 + 10));
        let req = w.pq_catch_up_request(100).unwrap();
        assert_eq!(req[0], zyn_custody::lightd::OP_BLOCKS_PQ);
        assert_eq!(u64::from_le_bytes(req[1..9].try_into().unwrap()), nu8 + 11);
        assert_eq!(u32::from_le_bytes(req[9..13].try_into().unwrap()), 2);
        let more = PqTx { index: 2, txid: [8; 32], spends: vec![], outputs: vec![out(3, 20_000, mine)] };
        let ev = w.take_pq_blocks(&reply(&[block(nu8 + 11, vec![more]), block(nu8 + 12, vec![])])).unwrap();
        assert_eq!(ev.len(), 1);
        assert!(w.pq_catch_up_request(100).is_none());
        assert_eq!(w.pq_view()["total"].as_u64(), Some(70_000));

        // A shield in flight: both coins wait, then one block spends one of
        // them and the other comes back when the shield expires unmined.
        w.unsent_pq = Some((w.pq.coins.clone(), nu8 + 20));
        w.confirm_sent().unwrap();
        assert_eq!((w.pq_view()["total"].as_u64(), w.pq_view()["pending"].as_u64()), (Some(0), Some(70_000)));
        let mut spend = [0u8; 36];
        spend[..32].copy_from_slice(&[7; 32]);
        spend[32..].copy_from_slice(&1u32.to_le_bytes());
        let spent = PqTx { index: 1, txid: [9; 32], spends: vec![spend], outputs: vec![] };
        w.blocks_request(nu8 + 13, 1, true);
        w.take_blocks(&reply(&[block(nu8 + 13, vec![spent])]), nu8 + 13).unwrap();
        assert_eq!(w.apply().unwrap(), vec![Event::PqSpent { zatoshi: 50_000, height: nu8 + 13, txid: [9; 32] }]);
        assert_eq!(w.pq_view()["pending"].as_u64(), Some(20_000));
        w.blocks_request(nu8 + 14, 1, true);
        w.take_blocks(&reply(&[block(nu8 + 21, vec![])]), nu8 + 21).unwrap_err();
        for h in nu8 + 14..=nu8 + 21 {
            w.blocks_request(h, 1, true);
            w.take_blocks(&reply(&[block(h, vec![])]), h).unwrap();
            w.apply().unwrap();
        }
        let v = w.pq_view();
        assert_eq!((v["total"].as_u64(), v["pending"].as_u64()), (Some(20_000), Some(0)), "expired, back");

        // Saved and read back, the PQ side is still there; a state without
        // it (the desktop's) reads too, with the PQ scan to redo.
        let bytes = w.encode_state().unwrap();
        let mut back = Wallet::new(sk, Network::TestNetwork).unwrap();
        back.load_state(&bytes).unwrap();
        assert_eq!(back.pq, w.pq);
        let desktop = &bytes[..bytes.len() - w.pq.encode().len()];
        let mut old = Wallet::new(sk, Network::TestNetwork).unwrap();
        old.load_state(desktop).unwrap();
        assert_eq!(old.pq, PqState::default());
    }
}
