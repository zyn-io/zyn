//! An outside verifier: who it is, how it receives the keys a replica needs,
//! and what it publishes (A77, DECISIONS §192.5).
//!
//! The journal is sealed (§93), so only key holders can replay it (§70.4).
//! An outside verifier is a key holder that is not us. Three things make one:
//!
//! 1. **A card** ([`Card`]): the verifier's two public keys, an Ed25519 key it
//!    signs attestations with and an X25519 key secrets are sealed to, plus a
//!    name, all signed by the first. It goes to the team in the open; the team
//!    checks its fingerprint with the verifier on a call.
//! 2. **A key handover** ([`seal_keys`], [`open_keys`]): the DA key and the
//!    vault viewing key, sealed to the card's X25519 key and signed by a team
//!    key the verifier pins. Nobody pastes a secret anywhere; the file can go
//!    by mail, chat or USB, and only the verifier's box opens it.
//! 3. **An attestation** ([`Attestation`]): "I reproduced root R at epoch E",
//!    signed by the card's Ed25519 key, in a small JSON document anyone can
//!    check against the public index (ZynScan, a script, a stranger).
//!
//! All three are deterministic byte strings under a domain tag; the JSON is a
//! rendering of them, and the signature is over the bytes, never the JSON.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use hkdf::Hkdf;
use sha2::{Digest, Sha256};

use crate::publish::IndexEntry;
use crate::sealbox;

pub const CARD_DOMAIN: &[u8] = b"zyn.verifier.card.v1";
pub const HANDOVER_MAGIC: &[u8; 8] = b"ZYNHOVR1";
pub const KEYS_MAGIC: &[u8; 8] = b"ZYNKEYS1";
pub const ATTEST_DOMAIN: &[u8] = b"zyn.attest.v1";
pub const CARD_PREFIX: &str = "zyn-verifier-card/1";

/// The attestation flags.
pub const REPLAYED: u8 = 1;
pub const ZCASH_CHECKED: u8 = 2;
pub const TERMS_FOLLOWED: u8 = 4;

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()).collect()
}

fn unhex_n<const N: usize>(s: &str) -> Option<[u8; N]> {
    unhex(s)?.try_into().ok()
}

/// `xxxx-xxxx-xxxx-xxxx-xxxx`: what two people read to each other.
pub fn grouped(digest: &[u8]) -> String {
    hex(&digest[..10]).as_bytes().chunks(4).map(|c| String::from_utf8_lossy(c).to_string()).collect::<Vec<_>>().join("-")
}

/// The fingerprint of a DA key: compared on a call, never the key itself.
pub fn key_fingerprint(label: &str, key: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(b"zyn.key.fingerprint.v1");
    h.update([label.len() as u8]);
    h.update(label.as_bytes());
    h.update(key);
    grouped(&h.finalize())
}

// ---------------------------------------------------------------------------
// Identity and card
// ---------------------------------------------------------------------------

/// A verifier's secret: one 32-byte seed, from which its signing key and its
/// sealing key are derived. On disk as 64 hex characters, mode 0600.
pub struct VerifierKey {
    pub sign: SigningKey,
    pub open: sealbox::Identity,
}

impl VerifierKey {
    pub fn from_seed(seed: &[u8; 32]) -> VerifierKey {
        let hk = Hkdf::<Sha256>::new(Some(b"zyn.verifier.key.v1"), seed);
        let (mut s, mut b) = ([0u8; 32], [0u8; 32]);
        hk.expand(b"sign", &mut s).expect("32-byte output");
        hk.expand(b"box", &mut b).expect("32-byte output");
        VerifierKey { sign: SigningKey::from_bytes(&s), open: sealbox::Identity::from_bytes(b) }
    }

    pub fn load(path: &std::path::Path) -> Result<VerifierKey, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let seed = unhex_n::<32>(&text).ok_or_else(|| format!("{} is not 64 hex characters", path.display()))?;
        Ok(VerifierKey::from_seed(&seed))
    }

    /// A new key file, mode 0600, never over an existing one.
    pub fn write_new(path: &std::path::Path) -> Result<VerifierKey, String> {
        use rand::RngCore;
        let mut seed = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut seed);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(path).map_err(|e| format!("cannot create {}: {e}", path.display()))?;
        std::io::Write::write_all(&mut f, format!("{}\n", hex(&seed)).as_bytes()).map_err(|e| e.to_string())?;
        Ok(VerifierKey::from_seed(&seed))
    }

    pub fn card(&self, name: &str) -> Result<Card, String> {
        Card::check_name(name)?;
        let mut c = Card { name: name.to_string(), sign: self.sign.verifying_key().to_bytes(), sealto: self.open.public(), sig: [0; 64] };
        c.sig = self.sign.sign(&c.body()).to_bytes();
        Ok(c)
    }
}

/// What a verifier hands the team: its public keys, signed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
    pub name: String,
    /// Signs its attestations.
    pub sign: [u8; 32],
    /// Secrets for it are sealed to this.
    pub sealto: [u8; 32],
    pub sig: [u8; 64],
}

impl Card {
    fn check_name(name: &str) -> Result<(), String> {
        if name.is_empty() || name.len() > 64 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
            return Err("a verifier name is 1–64 characters of A–Z, a–z, 0–9, '.', '_' or '-'".into());
        }
        Ok(())
    }

    fn body(&self) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(CARD_DOMAIN);
        b.push(self.name.len() as u8);
        b.extend_from_slice(self.name.as_bytes());
        b.extend_from_slice(&self.sign);
        b.extend_from_slice(&self.sealto);
        b
    }

    /// The two keys together, as people read them out.
    pub fn fingerprint(&self) -> String {
        let mut h = Sha256::new();
        h.update(CARD_DOMAIN);
        h.update(self.sign);
        h.update(self.sealto);
        grouped(&h.finalize())
    }

    pub fn render(&self) -> String {
        format!("{CARD_PREFIX} name={} sign={} box={} sig={}", self.name, hex(&self.sign), hex(&self.sealto), hex(&self.sig))
    }

    /// Parse and check a card line. A card whose signature does not verify
    /// is refused: the box key in it could have been swapped in transit.
    pub fn parse(line: &str) -> Result<Card, String> {
        let mut parts = line.split_whitespace();
        if parts.next() != Some(CARD_PREFIX) {
            return Err(format!("not a verifier card (it starts with {CARD_PREFIX})"));
        }
        let (mut name, mut sign, mut sealto, mut sig) = (None, None, None, None);
        for p in parts {
            let (k, v) = p.split_once('=').ok_or_else(|| format!("{p:?} is not key=value"))?;
            match k {
                "name" => name = Some(v.to_string()),
                "sign" => sign = unhex_n::<32>(v),
                "box" => sealto = unhex_n::<32>(v),
                "sig" => sig = unhex_n::<64>(v),
                _ => return Err(format!("unknown field {k:?} in a verifier card")),
            }
        }
        let c = Card {
            name: name.ok_or("the card has no name")?,
            sign: sign.ok_or("the card has no valid sign= key")?,
            sealto: sealto.ok_or("the card has no valid box= key")?,
            sig: sig.ok_or("the card has no valid sig=")?,
        };
        Card::check_name(&c.name)?;
        let vk = VerifyingKey::from_bytes(&c.sign).map_err(|_| "the card's sign= is not an Ed25519 key")?;
        vk.verify(&c.body(), &Signature::from_bytes(&c.sig)).map_err(|_| "the card's signature does not verify: it was altered")?;
        Ok(c)
    }
}

// ---------------------------------------------------------------------------
// The key handover
// ---------------------------------------------------------------------------

/// The secrets a verifier may be handed, and their sizes.
pub const ITEM_DA_KEY: &str = "da-key";
pub const ITEM_VAULT_FVK: &str = "vault-fvk";

fn item_len(label: &str) -> Option<usize> {
    match label {
        ITEM_DA_KEY => Some(32),
        ITEM_VAULT_FVK => Some(96),
        _ => None,
    }
}

fn check_item(label: &str, bytes: &[u8]) -> Result<(), String> {
    let want = item_len(label).ok_or_else(|| format!("{label:?} is not a secret a verifier is handed"))?;
    if bytes.len() != want {
        return Err(format!("{label} is {} bytes, not {want}", bytes.len()));
    }
    if label == ITEM_DA_KEY && bytes.iter().all(|b| *b == 0) {
        return Err("the all-zero DA key is not a key".into());
    }
    if label == ITEM_VAULT_FVK {
        let arr: [u8; 96] = bytes.try_into().expect("96 bytes");
        orchard::keys::FullViewingKey::from_bytes(&arr).ok_or("vault-fvk is not an Orchard full viewing key")?;
    }
    Ok(())
}

/// A sealed handover, opened.
#[derive(Debug, PartialEq, Eq)]
pub struct Handover {
    pub chain: u32,
    pub issued_at: u64,
    pub sender: [u8; 32],
    /// `(label, bytes)`, each checked for its kind.
    pub items: Vec<(String, Vec<u8>)>,
}

/// Seal `items` for the verifier on `card`, signed by `sender` (a team key
/// the verifier pins). Nothing secret is in the clear: the outside names the
/// chain, the time, the verifier and the sender.
pub fn seal_keys(card: &Card, sender: &SigningKey, chain: u32, issued_at: u64, items: &[(&str, &[u8])]) -> Result<Vec<u8>, String> {
    if items.is_empty() {
        return Err("nothing to hand over".into());
    }
    let mut plain = Vec::new();
    plain.extend_from_slice(KEYS_MAGIC);
    plain.extend_from_slice(&chain.to_be_bytes());
    plain.push(items.len() as u8);
    for (label, bytes) in items {
        check_item(label, bytes)?;
        plain.push(label.len() as u8);
        plain.extend_from_slice(label.as_bytes());
        plain.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        plain.extend_from_slice(bytes);
    }
    let sealed = sealbox::seal(&card.sealto, &plain)?;
    let mut out = Vec::new();
    out.extend_from_slice(HANDOVER_MAGIC);
    out.extend_from_slice(&chain.to_be_bytes());
    out.extend_from_slice(&issued_at.to_be_bytes());
    out.extend_from_slice(&card.sign);
    out.extend_from_slice(&sender.verifying_key().to_bytes());
    out.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
    out.extend_from_slice(&sealed);
    let sig = sender.sign(&out);
    out.extend_from_slice(&sig.to_bytes());
    Ok(out)
}

/// Open a handover with this verifier's key. `senders` are the team keys
/// this verifier accepts handovers from; one of them must have signed it.
pub fn open_keys(me: &VerifierKey, senders: &[[u8; 32]], bytes: &[u8]) -> Result<Handover, String> {
    const HEAD: usize = 8 + 4 + 8 + 32 + 32 + 4;
    if bytes.len() < HEAD + 64 || &bytes[..8] != HANDOVER_MAGIC {
        return Err("not a key handover (no ZYNHOVR1 header)".into());
    }
    let chain = u32::from_be_bytes(bytes[8..12].try_into().expect("4"));
    let issued_at = u64::from_be_bytes(bytes[12..20].try_into().expect("8"));
    let to: [u8; 32] = bytes[20..52].try_into().expect("32");
    let sender: [u8; 32] = bytes[52..84].try_into().expect("32");
    let len = u32::from_be_bytes(bytes[84..88].try_into().expect("4")) as usize;
    if bytes.len() != HEAD + len + 64 {
        return Err("the handover's length does not match its header".into());
    }
    if !senders.contains(&sender) {
        return Err(format!("signed by {}, which is not a team key this verifier accepts", hex(&sender)));
    }
    let vk = VerifyingKey::from_bytes(&sender).map_err(|_| "the sender is not an Ed25519 key")?;
    let sig = Signature::from_bytes(&bytes[HEAD + len..].try_into().expect("64"));
    vk.verify(&bytes[..HEAD + len], &sig).map_err(|_| "the handover's signature does not verify: it was altered")?;
    if to != me.sign.verifying_key().to_bytes() {
        return Err("this handover is for another verifier".into());
    }
    let plain = sealbox::open(&me.open, &bytes[HEAD..HEAD + len])?;
    let mut r = &plain[..];
    let mut take = |n: usize| -> Result<&[u8], String> {
        if r.len() < n {
            return Err("the sealed key list is truncated".to_string());
        }
        let (a, b) = r.split_at(n);
        r = b;
        Ok(a)
    };
    if take(8)? != KEYS_MAGIC {
        return Err("the sealed contents are not a key list".into());
    }
    if u32::from_be_bytes(take(4)?.try_into().expect("4")) != chain {
        return Err("the sealed key list is for another chain than its envelope".into());
    }
    let count = take(1)?[0] as usize;
    let mut items = Vec::new();
    for _ in 0..count {
        let l = take(1)?[0] as usize;
        let label = String::from_utf8(take(l)?.to_vec()).map_err(|_| "a label is not text")?;
        let n = u16::from_be_bytes(take(2)?.try_into().expect("2")) as usize;
        let b = take(n)?.to_vec();
        check_item(&label, &b)?;
        if items.iter().any(|(k, _): &(String, Vec<u8>)| *k == label) {
            return Err(format!("{label} appears twice"));
        }
        items.push((label, b));
    }
    if !r.is_empty() {
        return Err("bytes after the key list".into());
    }
    Ok(Handover { chain, issued_at, sender, items })
}

// ---------------------------------------------------------------------------
// The attestation
// ---------------------------------------------------------------------------

/// "Verifier V reproduced root R at epoch E of chain C, anchored in Zcash
/// transaction T at height H."
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attestation {
    pub chain: u32,
    pub epoch: u64,
    pub root: [u8; 32],
    pub anchor_id: [u8; 32],
    /// As the index names it.
    pub zcash_txid: String,
    pub zcash_height: u64,
    /// The sequencer term the replica held (0 before any handoff).
    pub term: u64,
    pub flags: u8,
    pub issued_at: u64,
    pub verifier: [u8; 32],
    pub sig: [u8; 64],
}

impl Attestation {
    fn body(&self) -> Result<Vec<u8>, String> {
        if self.zcash_txid.is_empty() || self.zcash_txid.len() > 128 || !self.zcash_txid.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("the Zcash txid is not 1–128 printable characters".into());
        }
        let mut b = Vec::new();
        b.extend_from_slice(ATTEST_DOMAIN);
        b.extend_from_slice(&self.chain.to_be_bytes());
        b.extend_from_slice(&self.epoch.to_be_bytes());
        b.extend_from_slice(&self.root);
        b.extend_from_slice(&self.anchor_id);
        b.push(self.zcash_txid.len() as u8);
        b.extend_from_slice(self.zcash_txid.as_bytes());
        b.extend_from_slice(&self.zcash_height.to_be_bytes());
        b.extend_from_slice(&self.term.to_be_bytes());
        b.push(self.flags);
        b.extend_from_slice(&self.issued_at.to_be_bytes());
        b.extend_from_slice(&self.verifier);
        Ok(b)
    }

    /// Sign the claim about `entry` as `key`.
    pub fn sign(chain: u32, entry: &IndexEntry, term: u64, flags: u8, issued_at: u64, key: &SigningKey) -> Result<Attestation, String> {
        let mut a = Attestation {
            chain,
            epoch: entry.epoch,
            root: entry.root,
            anchor_id: entry.anchor_id,
            zcash_txid: entry.txid.clone(),
            zcash_height: entry.height,
            term,
            flags: flags | REPLAYED,
            issued_at,
            verifier: key.verifying_key().to_bytes(),
            sig: [0; 64],
        };
        a.sig = key.sign(&a.body()?).to_bytes();
        Ok(a)
    }

    /// The signature is the verifier's, over exactly these fields.
    pub fn verify(&self) -> Result<(), String> {
        let vk = VerifyingKey::from_bytes(&self.verifier).map_err(|_| "the verifier key is not an Ed25519 key")?;
        vk.verify(&self.body()?, &Signature::from_bytes(&self.sig)).map_err(|_| "the attestation's signature does not verify".to_string())
    }

    /// What the public index says at this epoch agrees with the claim.
    pub fn check_against(&self, index: &[IndexEntry]) -> Result<(), String> {
        let e = index
            .iter()
            .find(|e| e.epoch == self.epoch)
            .ok_or_else(|| format!("the index has no anchor at epoch {}", self.epoch))?;
        if e.root != self.root || e.anchor_id != self.anchor_id {
            return Err(format!(
                "the index says root {} (anchor {}) at epoch {}, the verifier reproduced root {} (anchor {})",
                hex(&e.root),
                hex(&e.anchor_id),
                self.epoch,
                hex(&self.root),
                hex(&self.anchor_id)
            ));
        }
        if e.txid != self.zcash_txid {
            return Err(format!("the index puts epoch {} in Zcash transaction {}, the attestation in {}", self.epoch, e.txid, self.zcash_txid));
        }
        Ok(())
    }

    pub fn describe(&self) -> String {
        format!(
            "verifier {} reproduced root {} at epoch {} of chain {} (term {}; journals replayed from genesis; {}; {})",
            hex(&self.verifier),
            hex(&self.root),
            self.epoch,
            self.chain,
            self.term,
            if self.flags & ZCASH_CHECKED != 0 { "anchor checked on Zcash" } else { "anchor NOT checked on Zcash" },
            if self.flags & TERMS_FOLLOWED != 0 { "sequencer terms followed" } else { "sequencer terms not followed" },
        )
    }

    pub fn to_json(&self) -> String {
        serde_json::json!({
            "v": "zyn.attest.v1",
            "chain": self.chain,
            "epoch": self.epoch,
            "root": hex(&self.root),
            "anchor_id": hex(&self.anchor_id),
            "zcash_txid": self.zcash_txid,
            "zcash_height": self.zcash_height,
            "term": self.term,
            "replayed": self.flags & REPLAYED != 0,
            "zcash_checked": self.flags & ZCASH_CHECKED != 0,
            "terms_followed": self.flags & TERMS_FOLLOWED != 0,
            "flags": self.flags,
            "issued_at": self.issued_at,
            "verifier": hex(&self.verifier),
            "sig": hex(&self.sig),
        })
        .to_string()
    }

    /// Parse and verify. The booleans are a reading aid; `flags` is what is
    /// signed, and a document whose booleans disagree with it is refused.
    pub fn from_json(text: &str) -> Result<Attestation, String> {
        let v: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))?;
        if v.get("v").and_then(|x| x.as_str()) != Some("zyn.attest.v1") {
            return Err("not a zyn.attest.v1 document".into());
        }
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).ok_or_else(|| format!("{k} is missing"));
        let n = |k: &str| v.get(k).and_then(|x| x.as_u64()).ok_or_else(|| format!("{k} is missing or not a number"));
        let flags = u8::try_from(n("flags")?).map_err(|_| "flags out of range")?;
        let a = Attestation {
            chain: u32::try_from(n("chain")?).map_err(|_| "chain out of range")?,
            epoch: n("epoch")?,
            root: unhex_n(s("root")?).ok_or("root is not 32 bytes of hex")?,
            anchor_id: unhex_n(s("anchor_id")?).ok_or("anchor_id is not 32 bytes of hex")?,
            zcash_txid: s("zcash_txid")?.to_string(),
            zcash_height: n("zcash_height")?,
            term: n("term")?,
            flags,
            issued_at: n("issued_at")?,
            verifier: unhex_n(s("verifier")?).ok_or("verifier is not 32 bytes of hex")?,
            sig: unhex_n(s("sig")?).ok_or("sig is not 64 bytes of hex")?,
        };
        for (k, bit) in [("replayed", REPLAYED), ("zcash_checked", ZCASH_CHECKED), ("terms_followed", TERMS_FOLLOWED)] {
            if let Some(b) = v.get(k).and_then(|x| x.as_bool()) {
                if b != (flags & bit != 0) {
                    return Err(format!("{k} says {b} and the signed flags say otherwise"));
                }
            }
        }
        a.verify()?;
        Ok(a)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vkey(b: u8) -> VerifierKey {
        VerifierKey::from_seed(&[b; 32])
    }

    fn fvk() -> [u8; 96] {
        zyn_custody::shielded::VaultKeys::from_spending_key([7u8; 32]).unwrap().fvk().to_bytes()
    }

    #[test]
    fn a_card_round_trips_and_a_swapped_key_is_refused() {
        let k = vkey(1);
        let c = k.card("zcash-community-1").unwrap();
        let line = c.render();
        assert_eq!(Card::parse(&line).unwrap(), c);
        assert_eq!(c.fingerprint().len(), 24);
        // Someone in the middle puts their own box key in: the signature fails.
        let evil = vkey(2);
        let swapped = line.replace(&hex(&c.sealto), &hex(&evil.open.public()));
        assert!(Card::parse(&swapped).unwrap_err().contains("altered"));
        let renamed = line.replace("zcash-community-1", "zcash-community-2");
        assert!(Card::parse(&renamed).is_err());
        for bad in ["", "zyn-verifier-card/1", "zyn-verifier-card/1 name=x", "other name=x sign=00", &format!("{line} extra=1"), &line.replace("sig=", "sig=zz")] {
            assert!(Card::parse(bad).is_err(), "{bad:?}");
        }
        for name in ["", "has space", "ü", &"x".repeat(65)] {
            assert!(k.card(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn a_handover_opens_only_for_its_verifier_from_a_pinned_sender() {
        let me = vkey(1);
        let card = me.card("v1").unwrap();
        let team = SigningKey::from_bytes(&[9; 32]);
        let team_pk = team.verifying_key().to_bytes();
        let da = [0x5Au8; 32];
        let f = fvk();
        let bytes = seal_keys(&card, &team, 26460, 1_700_000_000, &[(ITEM_DA_KEY, &da), (ITEM_VAULT_FVK, &f)]).unwrap();
        // The secrets are not in the envelope.
        assert!(!bytes.windows(32).any(|w| w == da));
        let h = open_keys(&me, &[team_pk], &bytes).unwrap();
        assert_eq!(h.chain, 26460);
        assert_eq!(h.items, vec![(ITEM_DA_KEY.to_string(), da.to_vec()), (ITEM_VAULT_FVK.to_string(), f.to_vec())]);
        // Another verifier, an unpinned sender, an altered byte: refused.
        assert!(open_keys(&vkey(2), &[team_pk], &bytes).unwrap_err().contains("another verifier"));
        assert!(open_keys(&me, &[[3; 32]], &bytes).unwrap_err().contains("not a team key"));
        for at in [9, 13, 30, 60, 90, bytes.len() / 2, bytes.len() - 1] {
            let mut b = bytes.clone();
            b[at] ^= 1;
            assert!(open_keys(&me, &[team_pk], &b).is_err(), "byte {at}");
        }
        // A sender that re-signs someone else's envelope for itself still
        // cannot change what is inside: the seal is to the card's box key.
        for junk in [&b""[..], b"ZYNHOVR1", &bytes[..bytes.len() - 1], &[0u8; 300][..]] {
            assert!(open_keys(&me, &[team_pk], junk).is_err());
        }
        // What may be handed over is checked before sealing.
        assert!(seal_keys(&card, &team, 1, 0, &[(ITEM_DA_KEY, &[0u8; 32])]).is_err());
        assert!(seal_keys(&card, &team, 1, 0, &[(ITEM_DA_KEY, &[1u8; 31])]).is_err());
        assert!(seal_keys(&card, &team, 1, 0, &[("spending-key", &[1u8; 32])]).is_err());
        assert!(seal_keys(&card, &team, 1, 0, &[(ITEM_VAULT_FVK, &[1u8; 96])]).is_err());
        assert!(seal_keys(&card, &team, 1, 0, &[]).is_err());
        // Fingerprints are stable and do not reveal the key.
        assert_eq!(key_fingerprint(ITEM_DA_KEY, &da), key_fingerprint(ITEM_DA_KEY, &da));
        assert!(!key_fingerprint(ITEM_DA_KEY, &da).contains(&hex(&da)[..8]));
    }

    fn entry() -> IndexEntry {
        IndexEntry { epoch: 41, root: [0xAB; 32], anchor_id: [0xCD; 32], txid: "e3".repeat(32), height: 3_550_000 }
    }

    #[test]
    fn an_attestation_signs_the_index_entry_and_is_checked_against_the_index() {
        let k = vkey(1);
        let a = Attestation::sign(26460, &entry(), 1, ZCASH_CHECKED | TERMS_FOLLOWED, 1_800_000_000, &k.sign).unwrap();
        a.verify().unwrap();
        let json = a.to_json();
        let back = Attestation::from_json(&json).unwrap();
        assert_eq!(back, a);
        assert!(back.describe().contains("anchor checked on Zcash"));
        a.check_against(&[entry()]).unwrap();
        let mut other = entry();
        other.root = [1; 32];
        assert!(a.check_against(&[other]).unwrap_err().contains("reproduced root"));
        let mut moved = entry();
        moved.txid = "00".repeat(32);
        assert!(a.check_against(&[moved]).is_err());
        assert!(a.check_against(&[]).is_err());
        // Every signed field is covered: change any and it fails.
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        for (k, new) in [
            ("chain", serde_json::json!(212)),
            ("epoch", serde_json::json!(42)),
            ("root", serde_json::json!("00".repeat(32))),
            ("anchor_id", serde_json::json!("00".repeat(32))),
            ("zcash_txid", serde_json::json!("ff".repeat(32))),
            ("zcash_height", serde_json::json!(1)),
            ("term", serde_json::json!(2)),
            ("issued_at", serde_json::json!(1)),
            ("verifier", serde_json::json!(hex(&vkey(2).sign.verifying_key().to_bytes()))),
        ] {
            let mut w = v.clone();
            w[k] = new;
            assert!(Attestation::from_json(&w.to_string()).is_err(), "{k}");
        }
        // The readable booleans cannot claim what the flags do not.
        let mut lie = v.clone();
        lie["zcash_checked"] = serde_json::json!(false);
        assert!(Attestation::from_json(&lie.to_string()).unwrap_err().contains("signed flags"));
        let mut flags = v.clone();
        flags["flags"] = serde_json::json!(1);
        flags["zcash_checked"] = serde_json::json!(false);
        flags["terms_followed"] = serde_json::json!(false);
        assert!(Attestation::from_json(&flags.to_string()).is_err());
        // Malformed documents do not panic.
        for junk in ["", "{}", "[]", "null", r#"{"v":"zyn.attest.v1"}"#, r#"{"v":"zyn.attest.v1","chain":-1}"#, &json[..json.len() / 2]] {
            assert!(Attestation::from_json(junk).is_err(), "{junk:?}");
        }
        let mut bad_tx = entry();
        bad_tx.txid = "has space".into();
        assert!(Attestation::sign(1, &bad_tx, 0, 0, 0, &k.sign).is_err());
    }

    const PINNED_BODY: &str = "7b1cec212f0104eb6ca69caf7119c565bb405bdc3642ed441825d22bb29dabf6";
    const PINNED_SIG: &str = "75ef4f76e816331dd8b65ee1f2ca8edf95546da54dfad74766abfbc90192d287fb4fd3b47a96647581884d3659655434a2c8abf60ea68250c7b0e38edca5fa0d";

    /// Pinned bytes: a checker in another language (ZynScan's page, a
    /// stranger's script) reproduces exactly this message and signature.
    #[test]
    fn the_attestation_bytes_are_pinned() {
        let k = vkey(1);
        let a = Attestation::sign(26460, &entry(), 1, ZCASH_CHECKED, 1_800_000_000, &k.sign).unwrap();
        let body = a.body().unwrap();
        assert_eq!(&body[..13], ATTEST_DOMAIN);
        assert_eq!(body.len(), 13 + 4 + 8 + 32 + 32 + 1 + 64 + 8 + 8 + 1 + 8 + 32);
        assert_eq!(hex(&Sha256::digest(&body)), PINNED_BODY);
        assert_eq!(hex(&a.sig), PINNED_SIG);
        // Ed25519 is deterministic: the same key and message give one
        // signature, so the pin above holds on every machine.
    }
}
