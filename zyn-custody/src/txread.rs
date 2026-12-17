//! The Orchard and Ironwood actions of NU8's v7 transactions (ZIP 248).
//!
//! zcash_primitives 0.30, which everything else here builds and reads with,
//! stops at v6. The release that reads v7 (0.32) cannot be linked beside it —
//! the two pin incompatible bip32 versions — so this reads the one thing the
//! note walks, the compact-block server and the wallets need from a v7
//! transaction: its actions, in order, as the orchard types the rest of the
//! code already uses.
//!
//! The layout (zcash_primitives 0.32, `transaction::bytes::v7`):
//!
//! ```text
//! header        u32 0x80000007 · u32 versionGroupId 0x8787A320
//!               · u32 consensusBranchId · u32 expiryHeight
//! deltas        compactSize n · n × (compactSize type · compactSize variant · i64)
//! effects       compactSize n · n × (compactSize type · compactSize variant
//!                                    · compactSize len · len bytes)
//! auth          the same framing as effects
//! ```
//!
//! Every bundle is length-prefixed; those known to hold no Orchard-protocol
//! notes (transparent, coinbase, Sapling, fee, burn) are passed over by their
//! length, and a type this code does not know is an error. An Orchard (type 3) or Ironwood (type 4) effecting
//! bundle is `compactSize n (≥ 1) · n × action · flags`, an action
//! being `cv · nf · rk · cmx · epk` (32 bytes each) `· enc (580) · out (80)` —
//! the same 820 bytes, field for field, as in v5 and v6.
//!
//! Nothing here checks proofs or signatures: the transactions come from our
//! own Zebra, which validated them. What it must never do is misread one
//! silently, so anything it is not sure of — an Orchard or Ironwood bundle in
//! a variant it does not know, bytes left over, a count longer than the data —
//! is an error, and the walks stop on it rather than skip
//! ([`crate::shielded::ScanError::NewerFormat`]).

use orchard::note::{ExtractedNoteCommitment, Nullifier, TransmittedNoteCiphertext};
use orchard::primitives::redpallas::{SpendAuth, VerificationKey};
use orchard::value::ValueCommitment;
use orchard::Action;

/// `fOverwintered | 7`.
pub const V7_HEADER: u32 = 0x8000_0007;
/// ZIP 248's version group.
pub const V7_VERSION_GROUP_ID: u32 = 0x8787_A320;

const BUNDLE_ORCHARD: u64 = 3;
const BUNDLE_IRONWOOD: u64 = 4;
const VARIANT_DEFAULT: u64 = 0;
const ACTION_SIZE: usize = 32 * 5 + 580 + 80;

/// The transaction version its first four bytes claim: `Some(n)` for an
/// overwintered (v3 and later) transaction, `None` for anything else.
pub fn overwintered_version(raw: &[u8]) -> Option<u32> {
    let header = u32::from_le_bytes(raw.get(..4)?.try_into().ok()?);
    (header & 0x8000_0000 != 0).then_some(header & 0x7FFF_FFFF)
}

/// Whether the bytes start as a v7 transaction does.
pub fn is_v7(raw: &[u8]) -> bool {
    let word = |i: usize| raw.get(i..i + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    word(0) == Some(V7_HEADER) && word(4) == Some(V7_VERSION_GROUP_ID)
}

/// What a v7 transaction holds for the note walks.
pub struct V7Actions {
    pub branch: u32,
    pub expiry: u32,
    /// In transaction order — the order their commitments enter the tree.
    pub orchard: Vec<Action<()>>,
    pub ironwood: Vec<Action<()>>,
    /// Bundle types present besides Orchard and Ironwood — only those known
    /// to hold no Orchard-protocol notes (0, 1, 2, 5, 6) — read past.
    pub other_bundles: Vec<u64>,
    /// Bytes the transaction took: a block's next transaction starts here.
    pub len: usize,
}

/// Why a v7 transaction could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V7Error(pub &'static str);

impl core::fmt::Display for V7Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.0)
    }
}

struct Cursor<'a> {
    raw: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], V7Error> {
        let end = self.at.checked_add(n).ok_or(V7Error("length overflows"))?;
        let s = self.raw.get(self.at..end).ok_or(V7Error("transaction ends early"))?;
        self.at = end;
        Ok(s)
    }

    fn u32(&mut self) -> Result<u32, V7Error> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], V7Error> {
        let mut a = [0u8; N];
        a.copy_from_slice(self.take(N)?);
        Ok(a)
    }

    /// Bitcoin's compactSize, canonical encodings only, as Zcash requires.
    fn compact(&mut self) -> Result<u64, V7Error> {
        let first = self.take(1)?[0];
        let (value, min) = match first {
            0xfd => (u16::from_le_bytes(self.array::<2>()?) as u64, 0xfd),
            0xfe => (u32::from_le_bytes(self.array::<4>()?) as u64, 0x1_0000),
            0xff => (u64::from_le_bytes(self.array::<8>()?), 0x1_0000_0000),
            n => return Ok(n as u64),
        };
        if value < min {
            return Err(V7Error("non-canonical compactSize"));
        }
        // Zcash caps compactSize at 0x02000000 (MAX_COMPACT_SIZE).
        if value > 0x0200_0000 {
            return Err(V7Error("compactSize too large"));
        }
        Ok(value)
    }

    fn len(&mut self) -> Result<usize, V7Error> {
        usize::try_from(self.compact()?).map_err(|_| V7Error("length does not fit"))
    }
}

/// A compactSize at the start of `raw`: its value and how many bytes it took.
pub fn compact_size(raw: &[u8]) -> Result<(u64, usize), V7Error> {
    let mut c = Cursor { raw, at: 0 };
    let v = c.compact()?;
    Ok((v, c.at))
}

/// Reads one v7 transaction from the start of `raw` (which may go on past
/// it, as inside a block).
pub fn read_v7(raw: &[u8]) -> Result<V7Actions, V7Error> {
    let mut c = Cursor { raw, at: 0 };
    if c.u32()? != V7_HEADER || c.u32()? != V7_VERSION_GROUP_ID {
        return Err(V7Error("not a v7 transaction"));
    }
    let branch = c.u32()?;
    let expiry = c.u32()?;

    // mValuePoolDeltas: type · variant · i64.
    let deltas = c.len()?;
    for _ in 0..deltas {
        c.compact()?;
        c.compact()?;
        c.take(8)?;
    }

    let mut orchard = Vec::new();
    let mut ironwood = Vec::new();
    let mut other_bundles = Vec::new();
    // mEffectBundles, in strictly increasing bundle type.
    let effects = c.len()?;
    let mut last: Option<u64> = None;
    for _ in 0..effects {
        let kind = c.compact()?;
        let variant = c.compact()?;
        let len = c.len()?;
        let payload = c.take(len)?;
        if last.is_some_and(|l| kind <= l) {
            return Err(V7Error("effecting bundles out of order"));
        }
        last = Some(kind);
        match kind {
            BUNDLE_ORCHARD | BUNDLE_IRONWOOD => {
                if variant != VARIANT_DEFAULT {
                    return Err(V7Error("an Orchard or Ironwood bundle in a variant this build does not know"));
                }
                let actions = read_actions(payload)?;
                if kind == BUNDLE_ORCHARD {
                    orchard = actions;
                } else {
                    ironwood = actions;
                }
            }
            // Transparent, coinbase, Sapling, fee, ZIP 233 burn: none can
            // carry an Orchard-protocol note.
            0 | 1 | 2 | 5 | 6 => other_bundles.push(kind),
            // Anything newer arrives with a network upgrade this build
            // predates, and could be a new way into the trees: stop.
            _ => return Err(V7Error("a bundle type this build does not know")),
        }
    }

    // mAuthBundles: proofs and signatures, which Zebra has checked.
    let auths = c.len()?;
    for _ in 0..auths {
        c.compact()?;
        c.compact()?;
        let len = c.len()?;
        c.take(len)?;
    }

    Ok(V7Actions {
        branch,
        expiry,
        orchard,
        ironwood,
        other_bundles,
        len: c.at,
    })
}

/// An Orchard-protocol effecting bundle: `n · n × action · flags`.
fn read_actions(payload: &[u8]) -> Result<Vec<Action<()>>, V7Error> {
    let mut c = Cursor { raw: payload, at: 0 };
    let n = c.len()?;
    if n.checked_mul(ACTION_SIZE).is_none_or(|need| need > payload.len()) {
        return Err(V7Error("more actions than bytes"));
    }
    let mut actions = Vec::with_capacity(n);
    for _ in 0..n {
        let cv = c.array::<32>()?;
        let nf = c.array::<32>()?;
        let rk = c.array::<32>()?;
        let cmx = c.array::<32>()?;
        let epk_bytes = c.array::<32>()?;
        let enc_ciphertext = c.array::<580>()?;
        let out_ciphertext = c.array::<80>()?;
        let action = Action::from_parts(
            Option::from(Nullifier::from_bytes(&nf)).ok_or(V7Error("a nullifier is not a field element"))?,
            VerificationKey::<SpendAuth>::try_from(rk).map_err(|_| V7Error("rk is not a point"))?,
            Option::from(ExtractedNoteCommitment::from_bytes(&cmx)).ok_or(V7Error("cmx is not a field element"))?,
            TransmittedNoteCiphertext {
                epk_bytes,
                enc_ciphertext,
                out_ciphertext,
            },
            Option::from(ValueCommitment::from_bytes(&cv)).ok_or(V7Error("cv is not a point"))?,
            (),
        )
        .map_err(|_| V7Error("an action the orchard crate refuses"))?;
        actions.push(action);
    }
    // An empty bundle is omitted, never written with n = 0.
    if n == 0 {
        return Err(V7Error("an empty Orchard-protocol bundle"));
    }
    // Bits 0–2 are defined (spends, outputs, and the third v7 flag); the rest
    // are reserved and zero (V7_FLAGS_MASK upstream).
    let flags = c.take(1)?[0];
    if flags & !0b111 != 0 {
        return Err(V7Error("reserved bundle flags set"));
    }
    if c.at != payload.len() {
        return Err(V7Error("trailing bytes in an Orchard-protocol bundle"));
    }
    Ok(actions)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    struct Fixture {
        height: u64,
        expiry: u32,
        /// Zebra's reading: (nullifier, cmx), wire byte order.
        ironwood: Vec<([u8; 32], [u8; 32])>,
        raw: Vec<u8>,
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    pub(crate) fn mainnet() -> Vec<(u64, Vec<u8>)> {
        fixtures().into_iter().map(|f| (f.height, f.raw)).collect()
    }

    fn fixtures() -> Vec<Fixture> {
        include_str!("testdata/v7-mainnet.txt")
            .lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
            .map(|l| {
                let f: Vec<&str> = l.split(' ').collect();
                let ironwood = if f[3] == "-" {
                    vec![]
                } else {
                    f[3].split(',')
                        .map(|p| {
                            let (nf, cmx) = p.split_once(':').unwrap();
                            (unhex(nf).try_into().unwrap(), unhex(cmx).try_into().unwrap())
                        })
                        .collect()
                };
                Fixture {
                    height: f[0].parse().unwrap(),
                    expiry: f[2].parse().unwrap(),
                    ironwood,
                    raw: unhex(f[4]),
                }
            })
            .collect()
    }

    #[test]
    fn mainnet_v7_transactions_read_as_zebra_reads_them() {
        let all = fixtures();
        assert_eq!(all.len(), 3);
        for f in all {
            assert!(is_v7(&f.raw));
            assert_eq!(overwintered_version(&f.raw), Some(7));
            let t = read_v7(&f.raw).unwrap_or_else(|e| panic!("block {}: {e}", f.height));
            assert_eq!(t.len, f.raw.len(), "block {}: the whole transaction, no more", f.height);
            assert_eq!(t.branch, 0x42e1_3092);
            assert_eq!(t.expiry, f.expiry);
            assert!(t.orchard.is_empty());
            let got: Vec<_> = t.ironwood.iter().map(|a| (a.nullifier().to_bytes(), a.cmx().to_bytes())).collect();
            assert_eq!(got, f.ironwood, "block {}", f.height);
            // Transparent (0) and coinbase (1) are read past, not dropped silently.
            assert!(t.other_bundles.iter().all(|b| *b <= 1), "{:?}", t.other_bundles);
        }
    }

    #[test]
    fn a_transaction_inside_a_block_ends_where_it_ends() {
        let f = fixtures().remove(1);
        let mut raw = f.raw.clone();
        raw.extend_from_slice(&[0x05, 0x00, 0x00, 0x80]); // the next transaction's header
        assert_eq!(read_v7(&raw).unwrap().len, f.raw.len());
    }

    #[test]
    fn every_truncation_is_an_error_never_a_shorter_reading() {
        let f = fixtures().remove(1);
        for cut in 0..f.raw.len() {
            assert!(read_v7(&f.raw[..cut]).is_err(), "cut at {cut} of {}", f.raw.len());
        }
    }

    #[test]
    fn an_orchard_bundle_in_an_unknown_variant_is_refused() {
        // A coinbase-only v7 transaction with an extra, empty-actioned Ironwood
        // effecting bundle in variant 1 appended would be reordered; build one
        // directly instead: header, no deltas, one Ironwood bundle variant 1.
        let mut raw = Vec::new();
        raw.extend_from_slice(&V7_HEADER.to_le_bytes());
        raw.extend_from_slice(&V7_VERSION_GROUP_ID.to_le_bytes());
        raw.extend_from_slice(&0x42e1_3092u32.to_le_bytes());
        raw.extend_from_slice(&0u32.to_le_bytes());
        raw.push(0); // no deltas
        raw.extend_from_slice(&[1, 4, 1, 1, 0]); // one effect: type 4, variant 1, len 1, payload [0]
        raw.push(0); // no auth
        assert!(read_v7(&raw).err().unwrap().0.contains("variant"));
        // The same in the default variant, with zero actions, is not a bundle either.
        let n = raw.len();
        raw[n - 4] = 0;
        assert!(read_v7(&raw).err().unwrap().0.contains("empty"));
    }

    #[test]
    fn bundle_types_without_notes_are_passed_over_and_unknown_ones_refused() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&V7_HEADER.to_le_bytes());
        raw.extend_from_slice(&V7_VERSION_GROUP_ID.to_le_bytes());
        raw.extend_from_slice(&0x42e1_3092u32.to_le_bytes());
        raw.extend_from_slice(&9u32.to_le_bytes());
        raw.extend_from_slice(&[1, 5, 0]); // one delta: fee
        raw.extend_from_slice(&1000i64.to_le_bytes());
        let head = raw.clone();
        raw.extend_from_slice(&[1, 6, 0, 3, 0xaa, 0xbb, 0xcc]); // effect type 6 (burn), 3 bytes
        raw.extend_from_slice(&[1, 6, 0, 2, 0xdd, 0xee]); // auth type 6, 2 bytes
        let t = read_v7(&raw).unwrap();
        assert_eq!((t.len, t.expiry, t.other_bundles), (raw.len(), 9, vec![6]));
        assert!(t.orchard.is_empty() && t.ironwood.is_empty());
        let mut unknown = head;
        unknown.extend_from_slice(&[1, 9, 0, 3, 0xaa, 0xbb, 0xcc, 0]);
        assert!(read_v7(&unknown).err().unwrap().0.contains("does not know"));
    }

    #[test]
    fn non_canonical_sizes_are_refused() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&V7_HEADER.to_le_bytes());
        raw.extend_from_slice(&V7_VERSION_GROUP_ID.to_le_bytes());
        raw.extend_from_slice(&[0; 8]);
        raw.extend_from_slice(&[0xfd, 0x00, 0x00]); // zero deltas, written long
        raw.extend_from_slice(&[0, 0]);
        assert!(read_v7(&raw).err().unwrap().0.contains("non-canonical"));
    }

    #[test]
    fn versions_are_read_from_the_header() {
        assert_eq!(overwintered_version(&[0x05, 0, 0, 0x80]), Some(5));
        assert_eq!(overwintered_version(&[0x04, 0, 0, 0x00]), None);
        assert_eq!(overwintered_version(&[0x07, 0, 0]), None);
        assert!(!is_v7(&[0x07, 0, 0, 0x80, 0, 0, 0, 0]));
    }
}
