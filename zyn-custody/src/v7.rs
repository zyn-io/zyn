//! v7 transactions (ZIP 248), whole: read, written, and hashed.
//!
//! [`crate::txread`] reads only the actions the note walks need. Sending to a
//! post-quantum (Bonsai) address, or spending from one, needs more: a v7
//! transaction built from its parts, its identifier (`txid_digest`), its
//! authorizing data commitment (`auth_digest`), and the per-signature digest
//! every signer in it signs (the "variant 0 signature digest"). zcash_primitives
//! 0.32 computes these but cannot be linked beside the 0.30 the rest of this
//! crate uses (DECISIONS §199.2), so this module does it from ZIP 248 itself.
//!
//! It is checked against the chain: for real mainnet v7 transactions it must
//! reproduce Zebra's txid and authdigest byte for byte, and the Bonsai and
//! RedPallas signatures in them must verify under the digests it computes
//! (tests below, data in `testdata/v7-mainnet.jsonl`).
//!
//! The representation is deliberately byte-level: an Orchard-protocol action is
//! its 820 encoded bytes, a signature its 64. Converting from the `orchard`
//! crate's types happens where a transaction is built ([`crate::pq`]).
//!
//! Bundle types this module understands: transparent (0) with its legacy and
//! post-quantum lists, Orchard (3), Ironwood (4), and the value-only fee (5)
//! and ZIP 233 burn (6). Coinbase (1) and Sapling (2) bundles are kept as
//! opaque bytes so a transaction holding one still reads and writes back
//! unchanged, but [`Tx::txid_digest`] refuses them: their digests are not
//! implemented, and nothing here builds either.

use blake2b_simd::{Params, State};

pub use crate::txread::{V7_HEADER, V7_VERSION_GROUP_ID};

pub const BUNDLE_TRANSPARENT: u64 = 0;
pub const BUNDLE_COINBASE: u64 = 1;
pub const BUNDLE_SAPLING: u64 = 2;
pub const BUNDLE_ORCHARD: u64 = 3;
pub const BUNDLE_IRONWOOD: u64 = 4;
pub const BUNDLE_FEE: u64 = 5;
pub const BUNDLE_BURN: u64 = 6;

/// The encoded size of one Orchard-protocol action.
pub const ACTION_BYTES: usize = 32 * 5 + 580 + 80;
/// The encoded size of one PQ output (ZIP 273).
pub const PQ_OUTPUT_BYTES: usize = 42;
/// `sighashInfo` for sighash variant 0 with no associated data.
pub const SIGHASH_INFO_V0: &[u8] = &[0x00];

/// Why bytes are not a v7 transaction this module can handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

fn err<T>(m: impl Into<String>) -> Result<T, Error> {
    Err(Error(m.into()))
}

// ---------------------------------------------------------------- the parts

/// An outpoint plus `nSequence`: the effecting data of a legacy or PQ input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Input {
    /// The creating transaction's id, in chain byte order.
    pub txid: [u8; 32],
    pub index: u32,
    pub sequence: u32,
}

impl Input {
    pub fn prevout(&self) -> [u8; 36] {
        let mut o = [0u8; 36];
        o[..32].copy_from_slice(&self.txid);
        o[32..].copy_from_slice(&self.index.to_le_bytes());
        o
    }
}

/// A legacy transparent output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    pub value: i64,
    pub script: Vec<u8>,
}

/// A PQ output (ZIP 273): a value and a commitment to the script that spends it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PqOutput {
    pub value: i64,
    pub format: u8,
    pub scheme: u8,
    pub commitment: [u8; 32],
}

impl PqOutput {
    pub fn encode(&self) -> [u8; PQ_OUTPUT_BYTES] {
        let mut o = [0u8; PQ_OUTPUT_BYTES];
        o[..8].copy_from_slice(&self.value.to_le_bytes());
        o[8] = self.format;
        o[9] = self.scheme;
        o[10..].copy_from_slice(&self.commitment);
        o
    }

    fn decode(b: &[u8]) -> PqOutput {
        PqOutput {
            value: i64::from_le_bytes(b[..8].try_into().unwrap()),
            format: b[8],
            scheme: b[9],
            commitment: b[10..42].try_into().unwrap(),
        }
    }
}

/// The authorizing record of one input: `sighashInfo` and its script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputAuth {
    pub sighash_info: Vec<u8>,
    pub script_sig: Vec<u8>,
}

/// The transparent bundle (type 0, variant 0): legacy and PQ inputs and
/// outputs, and the lock time.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Transparent {
    pub vin: Vec<Input>,
    pub vout: Vec<Output>,
    pub pq_in: Vec<Input>,
    pub pq_out: Vec<PqOutput>,
    /// Present iff there is at least one input.
    pub lock_time: u32,
    /// In `vin` order, then in `pq_in` order. Empty while unsigned.
    pub vin_auth: Vec<InputAuth>,
    pub pq_auth: Vec<InputAuth>,
}

impl Transparent {
    fn has_inputs(&self) -> bool {
        !self.vin.is_empty() || !self.pq_in.is_empty()
    }

    fn is_empty(&self) -> bool {
        self.vin.is_empty() && self.vout.is_empty() && self.pq_in.is_empty() && self.pq_out.is_empty()
    }
}

/// An Orchard or Ironwood bundle (types 3 and 4, variant 0).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shielded {
    /// Each action's 820 encoded bytes: cv · nf · rk · cmx · epk · enc · out.
    pub actions: Vec<[u8; ACTION_BYTES]>,
    pub flags: u8,
    pub anchor: [u8; 32],
    pub proof: Vec<u8>,
    /// One per action: (`sighashInfo`, signature).
    pub spend_auth_sigs: Vec<(Vec<u8>, [u8; 64])>,
    pub binding_sig: (Vec<u8>, [u8; 64]),
}

/// A bundle kept as bytes: coinbase or Sapling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opaque {
    pub kind: u64,
    pub variant: u64,
    pub effects: Vec<u8>,
    pub auth: Option<Vec<u8>>,
}

/// A whole v7 transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tx {
    pub branch: u32,
    pub expiry: u32,
    /// `mValuePoolDeltas` in order: (bundle type, variant, nonzero value).
    pub deltas: Vec<(u64, u64, i64)>,
    pub transparent: Option<Transparent>,
    pub orchard: Option<Shielded>,
    pub ironwood: Option<Shielded>,
    pub opaque: Vec<Opaque>,
}

/// What the inputs of a transaction spend, which a signature digest commits
/// to and the transaction itself does not carry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Spent {
    /// Per legacy input, in `vin` order: the coin's value and scriptPubKey.
    pub legacy: Vec<(i64, Vec<u8>)>,
    /// Per PQ input, in `pq_in` order: the coin.
    pub pq: Vec<PqOutput>,
}

// ---------------------------------------------------------------- encoding

/// Bitcoin's compactSize.
pub fn write_compact(o: &mut Vec<u8>, n: u64) {
    match n {
        0..=0xfc => o.push(n as u8),
        0xfd..=0xffff => {
            o.push(0xfd);
            o.extend_from_slice(&(n as u16).to_le_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            o.push(0xfe);
            o.extend_from_slice(&(n as u32).to_le_bytes());
        }
        _ => {
            o.push(0xff);
            o.extend_from_slice(&n.to_le_bytes());
        }
    }
}

fn write_bytes(o: &mut Vec<u8>, b: &[u8]) {
    write_compact(o, b.len() as u64);
    o.extend_from_slice(b);
}

struct Cursor<'a> {
    raw: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(raw: &'a [u8]) -> Self {
        Cursor { raw, at: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self.at.checked_add(n).ok_or(Error("length overflows".into()))?;
        let s = self.raw.get(self.at..end).ok_or(Error("ends early".into()))?;
        self.at = end;
        Ok(s)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        Ok(self.take(N)?.try_into().unwrap())
    }

    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn i64(&mut self) -> Result<i64, Error> {
        Ok(i64::from_le_bytes(self.array()?))
    }

    fn compact(&mut self) -> Result<u64, Error> {
        let (v, used) = crate::txread::compact_size(&self.raw[self.at..]).map_err(|e| Error(e.0.into()))?;
        self.at += used;
        Ok(v)
    }

    fn len(&mut self) -> Result<usize, Error> {
        usize::try_from(self.compact()?).map_err(|_| Error("length does not fit".into()))
    }

    fn bytes(&mut self) -> Result<&'a [u8], Error> {
        let n = self.len()?;
        self.take(n)
    }

    fn done(&self) -> bool {
        self.at == self.raw.len()
    }
}

fn read_input(c: &mut Cursor) -> Result<Input, Error> {
    Ok(Input { txid: c.array()?, index: c.u32()?, sequence: c.u32()? })
}

fn write_input(o: &mut Vec<u8>, i: &Input) {
    o.extend_from_slice(&i.prevout());
    o.extend_from_slice(&i.sequence.to_le_bytes());
}

fn read_auths(c: &mut Cursor, n: usize) -> Result<Vec<InputAuth>, Error> {
    (0..n)
        .map(|_| {
            let sighash_info = c.bytes()?.to_vec();
            if sighash_info.is_empty() {
                return err("an empty sighashInfo");
            }
            Ok(InputAuth { sighash_info, script_sig: c.bytes()?.to_vec() })
        })
        .collect()
}

fn write_auth(o: &mut Vec<u8>, a: &InputAuth) {
    write_bytes(o, &a.sighash_info);
    write_bytes(o, &a.script_sig);
}

impl Transparent {
    fn effects(&self) -> Vec<u8> {
        let mut o = Vec::new();
        write_compact(&mut o, self.vin.len() as u64);
        self.vin.iter().for_each(|i| write_input(&mut o, i));
        write_compact(&mut o, self.vout.len() as u64);
        for out in &self.vout {
            o.extend_from_slice(&out.value.to_le_bytes());
            write_bytes(&mut o, &out.script);
        }
        o.extend_from_slice(&self.pq_effects());
        if self.has_inputs() {
            o.extend_from_slice(&self.lock_time.to_le_bytes());
        }
        o
    }

    /// `pq_in_count · pq_in · pq_out_count · pq_out`, as serialized — also
    /// the preimage of T.3.0d.
    fn pq_effects(&self) -> Vec<u8> {
        let mut o = Vec::new();
        write_compact(&mut o, self.pq_in.len() as u64);
        self.pq_in.iter().for_each(|i| write_input(&mut o, i));
        write_compact(&mut o, self.pq_out.len() as u64);
        self.pq_out.iter().for_each(|p| o.extend_from_slice(&p.encode()));
        o
    }

    fn auth(&self) -> Vec<u8> {
        let mut o = Vec::new();
        self.vin_auth.iter().for_each(|a| write_auth(&mut o, a));
        self.pq_auth.iter().for_each(|a| write_auth(&mut o, a));
        o
    }

    fn read_effects(b: &[u8]) -> Result<Transparent, Error> {
        let mut c = Cursor::new(b);
        let mut t = Transparent::default();
        for _ in 0..c.len()? {
            t.vin.push(read_input(&mut c)?);
        }
        for _ in 0..c.len()? {
            let value = c.i64()?;
            t.vout.push(Output { value, script: c.bytes()?.to_vec() });
        }
        for _ in 0..c.len()? {
            t.pq_in.push(read_input(&mut c)?);
        }
        for _ in 0..c.len()? {
            t.pq_out.push(PqOutput::decode(c.take(PQ_OUTPUT_BYTES)?));
        }
        if t.has_inputs() {
            t.lock_time = c.u32()?;
        }
        if !c.done() {
            return err("bytes after the transparent effecting data");
        }
        if t.is_empty() {
            return err("an empty transparent bundle");
        }
        Ok(t)
    }

    fn read_auth(&mut self, b: &[u8]) -> Result<(), Error> {
        let mut c = Cursor::new(b);
        self.vin_auth = read_auths(&mut c, self.vin.len())?;
        self.pq_auth = read_auths(&mut c, self.pq_in.len())?;
        if !c.done() {
            return err("bytes after the transparent authorizing data");
        }
        Ok(())
    }
}

impl Shielded {
    fn effects(&self) -> Vec<u8> {
        let mut o = Vec::new();
        write_compact(&mut o, self.actions.len() as u64);
        self.actions.iter().for_each(|a| o.extend_from_slice(a));
        o.push(self.flags);
        o
    }

    fn auth(&self) -> Vec<u8> {
        let mut o = Vec::new();
        o.extend_from_slice(&self.anchor);
        write_bytes(&mut o, &self.proof);
        o.extend_from_slice(&self.sigs());
        o
    }

    /// `vSpendAuthSigs · bindingSig`, each as an OrchardSignature encoding.
    fn sigs(&self) -> Vec<u8> {
        let mut o = Vec::new();
        for (info, sig) in self.spend_auth_sigs.iter().chain(core::iter::once(&self.binding_sig)) {
            write_bytes(&mut o, info);
            o.extend_from_slice(sig);
        }
        o
    }

    fn read(effects: &[u8], auth: Option<&[u8]>) -> Result<Shielded, Error> {
        let mut c = Cursor::new(effects);
        let n = c.len()?;
        if n == 0 {
            return err("an Orchard-protocol bundle with no actions");
        }
        let mut actions = Vec::with_capacity(n);
        for _ in 0..n {
            actions.push(c.array::<ACTION_BYTES>()?);
        }
        let flags = c.take(1)?[0];
        if !c.done() {
            return err("bytes after an Orchard-protocol bundle's flags");
        }
        let auth = auth.ok_or(Error("an Orchard-protocol bundle without authorizing data".into()))?;
        let mut c = Cursor::new(auth);
        let anchor = c.array()?;
        let proof = c.bytes()?.to_vec();
        let sig = |c: &mut Cursor| -> Result<(Vec<u8>, [u8; 64]), Error> {
            let info = c.bytes()?.to_vec();
            if info.is_empty() {
                return err("an empty sighashInfo");
            }
            Ok((info, c.array()?))
        };
        let spend_auth_sigs = (0..n).map(|_| sig(&mut c)).collect::<Result<Vec<_>, _>>()?;
        let binding_sig = sig(&mut c)?;
        if !c.done() {
            return err("bytes after an Orchard-protocol bundle's binding signature");
        }
        Ok(Shielded { actions, flags, anchor, proof, spend_auth_sigs, binding_sig })
    }
}

impl Tx {
    /// Reads one v7 transaction from the start of `raw`; returns it and the
    /// bytes it took.
    pub fn read(raw: &[u8]) -> Result<(Tx, usize), Error> {
        let mut c = Cursor::new(raw);
        if c.u32()? != V7_HEADER || c.u32()? != V7_VERSION_GROUP_ID {
            return err("not a v7 transaction");
        }
        let branch = c.u32()?;
        let expiry = c.u32()?;
        let mut deltas = Vec::new();
        for _ in 0..c.len()? {
            let (kind, variant, value) = (c.compact()?, c.compact()?, c.i64()?);
            if value == 0 {
                return err("a zero value pool delta");
            }
            if deltas.last().is_some_and(|&(k, _, _)| kind <= k) {
                return err("value pool deltas out of order");
            }
            deltas.push((kind, variant, value));
        }
        let read_map = |c: &mut Cursor<'_>| -> Result<Vec<(u64, u64, Vec<u8>)>, Error> {
            let mut m: Vec<(u64, u64, Vec<u8>)> = Vec::new();
            for _ in 0..c.len()? {
                let (kind, variant) = (c.compact()?, c.compact()?);
                let body = c.bytes()?.to_vec();
                if m.last().is_some_and(|(k, _, _)| kind <= *k) {
                    return err("bundles out of order");
                }
                m.push((kind, variant, body));
            }
            Ok(m)
        };
        let effects = read_map(&mut c)?;
        let auths = read_map(&mut c)?;
        let len = c.at;

        // One variant per bundle type across all three maps.
        let variant_of = |kind: u64| {
            deltas
                .iter()
                .map(|d| (d.0, d.1))
                .chain(effects.iter().map(|e| (e.0, e.1)))
                .chain(auths.iter().map(|a| (a.0, a.1)))
                .filter(|(k, _)| *k == kind)
                .map(|(_, v)| v)
                .collect::<Vec<_>>()
        };
        let mut kinds: Vec<u64> = deltas.iter().map(|d| d.0).chain(effects.iter().map(|e| e.0)).collect();
        kinds.sort_unstable();
        kinds.dedup();
        for k in &kinds {
            let vs = variant_of(*k);
            if vs.iter().any(|v| *v != vs[0]) {
                return err(format!("bundle type {k} in two variants"));
            }
            if vs[0] != 0 {
                return err(format!("bundle type {k} in variant {}, which this build does not know", vs[0]));
            }
        }
        for (k, _, _) in &auths {
            if !effects.iter().any(|e| e.0 == *k) {
                return err(format!("authorizing data for bundle type {k} without effecting data"));
            }
        }

        let auth_of = |kind: u64| auths.iter().find(|a| a.0 == kind).map(|a| a.2.as_slice());
        let mut tx = Tx { branch, expiry, deltas, transparent: None, orchard: None, ironwood: None, opaque: Vec::new() };
        for (kind, variant, body) in &effects {
            match *kind {
                BUNDLE_TRANSPARENT => {
                    let mut t = Transparent::read_effects(body)?;
                    match auth_of(BUNDLE_TRANSPARENT) {
                        Some(a) => t.read_auth(a)?,
                        None if t.has_inputs() => return err("transparent inputs without authorizing data"),
                        None => {}
                    }
                    if auth_of(BUNDLE_TRANSPARENT).is_some() && !t.has_inputs() {
                        return err("transparent authorizing data without inputs");
                    }
                    tx.transparent = Some(t);
                }
                BUNDLE_ORCHARD => tx.orchard = Some(Shielded::read(body, auth_of(*kind))?),
                BUNDLE_IRONWOOD => tx.ironwood = Some(Shielded::read(body, auth_of(*kind))?),
                BUNDLE_COINBASE | BUNDLE_SAPLING => tx.opaque.push(Opaque {
                    kind: *kind,
                    variant: *variant,
                    effects: body.clone(),
                    auth: auth_of(*kind).map(<[u8]>::to_vec),
                }),
                k => return err(format!("bundle type {k}, which this build does not know")),
            }
        }
        Ok((tx, len))
    }

    /// The whole transaction, as it goes on the wire.
    pub fn write(&self) -> Vec<u8> {
        let mut o = Vec::new();
        o.extend_from_slice(&self.header());
        write_compact(&mut o, self.deltas.len() as u64);
        o.extend_from_slice(&self.deltas_bytes());
        let (effects, auths) = self.maps();
        for map in [effects, auths] {
            write_compact(&mut o, map.len() as u64);
            for (kind, variant, body) in map {
                write_compact(&mut o, kind);
                write_compact(&mut o, variant);
                write_bytes(&mut o, &body);
            }
        }
        o
    }

    fn header(&self) -> [u8; 16] {
        let mut h = [0u8; 16];
        h[..4].copy_from_slice(&V7_HEADER.to_le_bytes());
        h[4..8].copy_from_slice(&V7_VERSION_GROUP_ID.to_le_bytes());
        h[8..12].copy_from_slice(&self.branch.to_le_bytes());
        h[12..].copy_from_slice(&self.expiry.to_le_bytes());
        h
    }

    fn deltas_bytes(&self) -> Vec<u8> {
        let mut o = Vec::new();
        for (kind, variant, value) in &self.deltas {
            write_compact(&mut o, *kind);
            write_compact(&mut o, *variant);
            o.extend_from_slice(&value.to_le_bytes());
        }
        o
    }

    /// `mEffectBundles` and `mAuthBundles`, in bundle type order.
    #[allow(clippy::type_complexity)]
    fn maps(&self) -> (Vec<(u64, u64, Vec<u8>)>, Vec<(u64, u64, Vec<u8>)>) {
        let mut effects = Vec::new();
        let mut auths = Vec::new();
        for o in &self.opaque {
            effects.push((o.kind, o.variant, o.effects.clone()));
            if let Some(a) = &o.auth {
                auths.push((o.kind, o.variant, a.clone()));
            }
        }
        if let Some(t) = &self.transparent {
            effects.push((BUNDLE_TRANSPARENT, 0, t.effects()));
            if t.has_inputs() {
                auths.push((BUNDLE_TRANSPARENT, 0, t.auth()));
            }
        }
        for (kind, b) in [(BUNDLE_ORCHARD, &self.orchard), (BUNDLE_IRONWOOD, &self.ironwood)] {
            if let Some(b) = b {
                effects.push((kind, 0, b.effects()));
                auths.push((kind, 0, b.auth()));
            }
        }
        effects.sort_by_key(|e| e.0);
        auths.sort_by_key(|a| a.0);
        (effects, auths)
    }

    /// The value of `mValuePoolDeltas[kind]`, zero when absent.
    pub fn delta(&self, kind: u64) -> i64 {
        self.deltas.iter().find(|d| d.0 == kind).map_or(0, |d| d.2)
    }

    /// The fee the transaction pays: the negated fee bundle delta.
    pub fn fee(&self) -> i64 {
        -self.delta(BUNDLE_FEE)
    }

    // ------------------------------------------------------------ digests

    /// The transaction identifier, in chain byte order (ZIP 248, TxId Digest).
    pub fn txid_digest(&self) -> Result<[u8; 32], Error> {
        if let Some(o) = self.opaque.first() {
            return err(format!("the digest of bundle type {} is not implemented", o.kind));
        }
        let mut effects = Vec::new();
        if let Some(t) = &self.transparent {
            effects.push((BUNDLE_TRANSPARENT, transparent_effects_digest(t)));
        }
        if let Some(b) = &self.orchard {
            effects.push((BUNDLE_ORCHARD, shielded_effects_digest(b, &ORCHARD_PERSONAL)));
        }
        if let Some(b) = &self.ironwood {
            effects.push((BUNDLE_IRONWOOD, shielded_effects_digest(b, &IRONWOOD_PERSONAL)));
        }
        let mut e = hasher(b"ZTxIdEffBnd_Hash");
        for (kind, d) in effects {
            tag(&mut e, kind, &d);
        }
        let mut t = hasher(&branch_personal(b"ZcashTxHash_", self.branch));
        t.update(&hash(b"ZTxIdHeadersH_v7", &self.header()));
        t.update(&hash(b"ZTxIdVPDeltaHash", &self.deltas_bytes()));
        t.update(e.finalize().as_bytes());
        Ok(digest(t))
    }

    /// The authorizing data commitment (ZIP 248, Authorizing Data Commitment).
    pub fn auth_digest(&self) -> Result<[u8; 32], Error> {
        if let Some(o) = self.opaque.first() {
            return err(format!("the digest of bundle type {} is not implemented", o.kind));
        }
        let mut a = hasher(b"ZTxAuthBnd__Hash");
        if let Some(t) = self.transparent.as_ref().filter(|t| t.has_inputs()) {
            let mut h = hasher(b"ZTxAuthTransH_v7");
            for auth in &t.vin_auth {
                let mut o = Vec::new();
                write_auth(&mut o, auth);
                h.update(&o);
            }
            let mut pq = Vec::new();
            t.pq_auth.iter().for_each(|x| write_auth(&mut pq, x));
            h.update(&hash(b"ZTxAuthPqTrnHash", &pq));
            tag(&mut a, BUNDLE_TRANSPARENT, &digest(h));
        }
        for (kind, b, personal) in [
            (BUNDLE_ORCHARD, &self.orchard, b"ZTxAuthOrchaH_v7"),
            (BUNDLE_IRONWOOD, &self.ironwood, b"ZTxAuthIrnwdHash"),
        ] {
            if let Some(b) = b {
                let mut h = hasher(personal);
                h.update(&b.anchor);
                h.update(&b.proof);
                h.update(&b.sigs());
                tag(&mut a, kind, &digest(h));
            }
        }
        let mut t = hasher(&branch_personal(b"ZTxAuthHash_", self.branch));
        t.update(a.finalize().as_bytes());
        Ok(digest(t))
    }

    /// The variant 0 signature digest of one signature in bundle `kind`, with
    /// that bundle's `context` (ZIP 248, Variant 0 Signature Digest).
    pub fn signature_digest(&self, spent: &Spent, kind: u64, context: &[u8]) -> Result<[u8; 32], Error> {
        let t = self.transparent.as_ref();
        let (nvin, npq) = t.map_or((0, 0), |t| (t.vin.len(), t.pq_in.len()));
        if spent.legacy.len() != nvin || spent.pq.len() != npq {
            return err("the spent coins do not match the inputs");
        }
        let mut amounts = Vec::new();
        let mut scripts = Vec::new();
        for (value, script) in &spent.legacy {
            amounts.extend_from_slice(&value.to_le_bytes());
            write_bytes(&mut scripts, script);
        }
        let mut pq = Vec::new();
        for coin in &spent.pq {
            pq.extend_from_slice(&coin.encode());
        }
        let mut h = hasher(b"ZcashSigHash_v7_");
        h.update(&[0x00]);
        h.update(&self.txid_digest()?);
        h.update(&hash(b"ZTxTrAmountsHash", &amounts));
        h.update(&hash(b"ZTxTrScriptsHash", &scripts));
        h.update(&hash(b"ZTxPqSpentOutHsh", &pq));
        let mut k = Vec::new();
        write_compact(&mut k, kind);
        write_compact(&mut k, 0);
        h.update(&k);
        h.update(context);
        Ok(digest(h))
    }

    /// The digest the `i`th PQ input's signature signs.
    pub fn pq_input_digest(&self, spent: &Spent, i: usize) -> Result<[u8; 32], Error> {
        let t = self.transparent.as_ref().ok_or(Error("no transparent bundle".into()))?;
        let input = t.pq_in.get(i).ok_or(Error("no such PQ input".into()))?;
        let coin = spent.pq.get(i).ok_or(Error("no spent coin for that PQ input".into()))?;
        let mut ctx = Vec::with_capacity(100);
        ctx.extend_from_slice(b"ZTxPqSigContext_");
        ctx.extend_from_slice(&input.prevout());
        ctx.extend_from_slice(&coin.encode());
        ctx.extend_from_slice(&input.sequence.to_le_bytes());
        ctx.extend_from_slice(&u16::try_from(i).map_err(|_| Error("input index".into()))?.to_le_bytes());
        self.signature_digest(spent, BUNDLE_TRANSPARENT, &ctx)
    }

    /// The digest the `i`th legacy input's signature signs.
    pub fn legacy_input_digest(&self, spent: &Spent, i: usize) -> Result<[u8; 32], Error> {
        let t = self.transparent.as_ref().ok_or(Error("no transparent bundle".into()))?;
        let input = t.vin.get(i).ok_or(Error("no such input".into()))?;
        let (value, script) = spent.legacy.get(i).ok_or(Error("no spent coin for that input".into()))?;
        let mut ctx = Vec::new();
        ctx.extend_from_slice(&input.prevout());
        ctx.extend_from_slice(&value.to_le_bytes());
        write_bytes(&mut ctx, script);
        ctx.extend_from_slice(&input.sequence.to_le_bytes());
        ctx.extend_from_slice(&u16::try_from(i).map_err(|_| Error("input index".into()))?.to_le_bytes());
        self.signature_digest(spent, BUNDLE_TRANSPARENT, &ctx)
    }

    /// The digest an Orchard-protocol spend authorization signature for
    /// action `i` signs, in bundle `kind` (3 or 4).
    pub fn spend_auth_digest(&self, spent: &Spent, kind: u64, i: usize) -> Result<[u8; 32], Error> {
        let i = u16::try_from(i).map_err(|_| Error("action index".into()))?;
        self.signature_digest(spent, kind, &i.to_le_bytes())
    }

    /// The digest an Orchard-protocol binding signature signs.
    pub fn binding_digest(&self, spent: &Spent, kind: u64) -> Result<[u8; 32], Error> {
        self.signature_digest(spent, kind, &[])
    }
}

struct ShieldedPersonal {
    effects: &'static [u8; 16],
    compact: &'static [u8; 16],
    memos: &'static [u8; 16],
    noncompact: &'static [u8; 16],
}

const ORCHARD_PERSONAL: ShieldedPersonal = ShieldedPersonal {
    effects: b"ZTxIdOrchardH_v7",
    compact: b"ZTxIdOrcActCHash",
    memos: b"ZTxIdOrcActMHash",
    noncompact: b"ZTxIdOrcActNHash",
};

const IRONWOOD_PERSONAL: ShieldedPersonal = ShieldedPersonal {
    effects: b"ZTxIdIronwd_Hash",
    compact: b"ZTxIdIrnActCH_v6",
    memos: b"ZTxIdIrnActMH_v6",
    noncompact: b"ZTxIdIrnActNH_v6",
};

fn shielded_effects_digest(b: &Shielded, p: &ShieldedPersonal) -> [u8; 32] {
    let (mut c, mut m, mut n) = (hasher(p.compact), hasher(p.memos), hasher(p.noncompact));
    for a in &b.actions {
        let (cv, nf, rk, cmx, epk) = (&a[0..32], &a[32..64], &a[64..96], &a[96..128], &a[128..160]);
        let enc = &a[160..740];
        let out = &a[740..820];
        c.update(nf);
        c.update(cmx);
        c.update(epk);
        c.update(&enc[..52]);
        m.update(&enc[52..564]);
        n.update(cv);
        n.update(rk);
        n.update(&enc[564..]);
        n.update(out);
    }
    let mut h = hasher(p.effects);
    h.update(c.finalize().as_bytes());
    h.update(m.finalize().as_bytes());
    h.update(n.finalize().as_bytes());
    h.update(&[b.flags]);
    digest(h)
}

fn transparent_effects_digest(t: &Transparent) -> [u8; 32] {
    let mut prevouts = Vec::new();
    let mut sequences = Vec::new();
    for i in &t.vin {
        prevouts.extend_from_slice(&i.prevout());
        sequences.extend_from_slice(&i.sequence.to_le_bytes());
    }
    let mut outputs = Vec::new();
    for o in &t.vout {
        outputs.extend_from_slice(&o.value.to_le_bytes());
        write_bytes(&mut outputs, &o.script);
    }
    let mut h = hasher(b"ZTxIdTranspaH_v7");
    h.update(&hash(b"ZTxIdPrevoutHash", &prevouts));
    h.update(&hash(b"ZTxIdSequencHash", &sequences));
    h.update(&hash(b"ZTxIdOutputsHash", &outputs));
    h.update(&hash(b"ZTxIdPqTrnspHash", &t.pq_effects()));
    if t.has_inputs() {
        h.update(&t.lock_time.to_le_bytes());
    }
    digest(h)
}

fn hasher(personal: &[u8; 16]) -> State {
    Params::new().hash_length(32).personal(personal).to_state()
}

fn hash(personal: &[u8; 16], data: &[u8]) -> [u8; 32] {
    let mut h = hasher(personal);
    h.update(data);
    digest(h)
}

fn digest(h: State) -> [u8; 32] {
    h.finalize().as_bytes().try_into().unwrap()
}

fn branch_personal(prefix: &[u8; 12], branch: u32) -> [u8; 16] {
    let mut p = [0u8; 16];
    p[..12].copy_from_slice(prefix);
    p[12..].copy_from_slice(&branch.to_le_bytes());
    p
}

/// `bundleType · bundleVariant (0) · digest`, into a map digest.
fn tag(h: &mut State, kind: u64, d: &[u8; 32]) {
    let mut k = Vec::new();
    write_compact(&mut k, kind);
    write_compact(&mut k, 0);
    h.update(&k);
    h.update(d);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_empty_pq_spent_outputs_digest_is_zip_248s() {
        // ZIP 248 gives this constant for a transaction with no PQ inputs.
        let d = hash(b"ZTxPqSpentOutHsh", &[]);
        assert_eq!(
            hex(&d),
            "a75ca9c4c29a38765ce37eeae16602daa650c1b1e89c2b08373602761da37aa9"
        );
    }

    #[test]
    fn a_pq_output_encodes_as_zip_273s_worked_example() {
        let mut commitment = [0u8; 32];
        commitment.copy_from_slice(&unhex("17dd8d3d7131697cd5ed50ee385fa59086385a1ae1297a4c4f90edd7b0608ac2"));
        let o = PqOutput { value: 100 * 100_000_000, format: 0, scheme: 1, commitment };
        assert_eq!(
            hex(&o.encode()),
            "00e40b5402000000000117dd8d3d7131697cd5ed50ee385fa59086385a1ae1297a4c4f90edd7b0608ac2"
        );
    }

    /// Real mainnet v7 transactions: `testdata/v7-mainnet.jsonl`, or the
    /// file `ZYN_V7_SAMPLE` names (the full collection is several megabytes).
    fn chain_sample() -> Vec<serde_json::Value> {
        let path = std::env::var("ZYN_V7_SAMPLE")
            .unwrap_or_else(|_| concat!(env!("CARGO_MANIFEST_DIR"), "/src/testdata/v7-mainnet.jsonl").into());
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{path}: {e}"))
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn display(b: &[u8; 32]) -> String {
        let mut r = *b;
        r.reverse();
        hex(&r)
    }

    fn spent_of(r: &serde_json::Value) -> Spent {
        Spent {
            legacy: r["spent_legacy"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| (s["value"].as_i64().unwrap(), unhex(s["script"].as_str().unwrap())))
                .collect(),
            pq: r["spent_pq"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| PqOutput {
                    value: s["value"].as_i64().unwrap(),
                    format: s["format"].as_u64().unwrap() as u8,
                    scheme: s["scheme"].as_u64().unwrap() as u8,
                    commitment: unhex(s["commitment"].as_str().unwrap()).try_into().unwrap(),
                })
                .collect(),
        }
    }

    /// The pushes of a push-only script.
    fn pushes(script: &[u8]) -> Vec<Vec<u8>> {
        let mut c = Cursor::new(script);
        let mut out = Vec::new();
        while !c.done() {
            let op = c.take(1).unwrap()[0];
            let n = match op {
                0x01..=0x4b => op as usize,
                0x4c => c.take(1).unwrap()[0] as usize,
                0x4d => u16::from_le_bytes(c.array().unwrap()) as usize,
                0x4e => u32::from_le_bytes(c.array().unwrap()) as usize,
                _ => panic!("not a push: {op:#x}"),
            };
            out.push(c.take(n).unwrap().to_vec());
        }
        out
    }

    #[test]
    fn mainnet_v7_transactions_read_back_and_hash_as_zebra_does() {
        let (mut ids, mut pq_sigs, mut legacy_sigs, mut shielded_sigs) = (0, 0, 0, 0);
        for r in chain_sample() {
            let raw = unhex(r["hex"].as_str().unwrap());
            let (tx, len) = Tx::read(&raw).unwrap_or_else(|e| panic!("{}: {e}", r["txid"]));
            assert_eq!(len, raw.len(), "{}", r["txid"]);
            assert_eq!(tx.write(), raw, "{} does not write back", r["txid"]);
            if r["coinbase"].as_bool().unwrap() {
                continue; // the coinbase bundle's digest is not implemented
            }
            let txid = tx.txid_digest().unwrap();
            assert_eq!(display(&txid), r["txid"].as_str().unwrap(), "txid");
            assert_eq!(display(&tx.auth_digest().unwrap()), r["authdigest"].as_str().unwrap(), "authdigest of {}", r["txid"]);
            ids += 1;

            let spent = spent_of(&r);
            if let Some(t) = &tx.transparent {
                for (i, a) in t.pq_auth.iter().enumerate() {
                    assert_eq!(a.sighash_info, SIGHASH_INFO_V0);
                    let p = pushes(&a.script_sig);
                    let body = p.last().unwrap();
                    // The single-key body: push 40 · key · OP_CHECKPQSIG.
                    assert_eq!((body.len(), body[0], body[41]), (42, 0x28, 0xba), "{} not single-key", r["txid"]);
                    let d = tx.pq_input_digest(&spent, i).unwrap();
                    assert!(zpq_blake2_160::verify(&body[1..41], &d, b"ZcashT", &p[0]), "{} PQ input {i}", r["txid"]);
                    pq_sigs += 1;
                }
                for (i, a) in t.vin_auth.iter().enumerate() {
                    let p = pushes(&a.script_sig);
                    let (sig, key) = (&p[0], &p[1]);
                    assert_eq!(*sig.last().unwrap(), 0x01, "SIGHASH_ALL");
                    let d = tx.legacy_input_digest(&spent, i).unwrap();
                    let secp = secp256k1::Secp256k1::verification_only();
                    let msg = secp256k1::Message::from_digest_slice(&d).unwrap();
                    let sig = secp256k1::ecdsa::Signature::from_der(&sig[..sig.len() - 1]).unwrap();
                    let key = secp256k1::PublicKey::from_slice(key).unwrap();
                    secp.verify_ecdsa(&msg, &sig, &key).unwrap_or_else(|e| panic!("{} input {i}: {e}", r["txid"]));
                    legacy_sigs += 1;
                }
            }
            for (kind, b) in [(BUNDLE_ORCHARD, &tx.orchard), (BUNDLE_IRONWOOD, &tx.ironwood)] {
                let Some(b) = b else { continue };
                for (i, (a, (info, sig))) in b.actions.iter().zip(&b.spend_auth_sigs).enumerate() {
                    assert_eq!(info, SIGHASH_INFO_V0);
                    let rk: [u8; 32] = a[64..96].try_into().unwrap();
                    let rk = orchard::primitives::redpallas::VerificationKey::<orchard::primitives::redpallas::SpendAuth>::try_from(rk).unwrap();
                    let d = tx.spend_auth_digest(&spent, kind, i).unwrap();
                    let sig = orchard::primitives::redpallas::Signature::<orchard::primitives::redpallas::SpendAuth>::from(*sig);
                    assert!(rk.verify(&d, &sig).is_ok(), "{} bundle {kind} action {i}", r["txid"]);
                    shielded_sigs += 1;
                }
            }
        }
        eprintln!("{ids} txids, {pq_sigs} Bonsai, {legacy_sigs} ECDSA, {shielded_sigs} spend-auth signatures");
        assert!(ids > 0 && pq_sigs > 0 && legacy_sigs > 0);
    }

    pub(crate) fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    pub(crate) fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }
}
