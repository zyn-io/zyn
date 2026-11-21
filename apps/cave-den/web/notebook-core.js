// The notebook's keys, sealing, index merge and recovery codes. Plain ES module,
// WebCrypto only, no imports: the page and the tests both load it as it is.

const subtle = globalThis.crypto.subtle;
const enc = new TextEncoder();
const dec = new TextDecoder();

const unhex = (h) => Uint8Array.from(h.match(/../g).map((x) => parseInt(x, 16)));
const hex = (u8) => [...u8].map((x) => x.toString(16).padStart(2, '0')).join('');
const b64 = (u8) => { let s = ''; for (const x of u8) s += String.fromCharCode(x); return btoa(s); };
const unb64 = (s) => Uint8Array.from(atob(s), (c) => c.charCodeAt(0));
const rand = (n) => globalThis.crypto.getRandomValues(new Uint8Array(n));

export const newKey = () => rand(32);

async function hkdf(ikm, info, bytes = 32) {
  const base = await subtle.importKey('raw', ikm, 'HKDF', false, ['deriveBits']);
  const bits = await subtle.deriveBits({ name: 'HKDF', hash: 'SHA-256', salt: new Uint8Array(0), info: enc.encode(info) }, base, bytes * 8);
  return new Uint8Array(bits);
}

// The index page's id, key and write secret all come from the notebook key.
export async function indexOf(nbKey) {
  const [id, key, write] = await Promise.all([
    hkdf(nbKey, 'epeaky notebook index id'),
    hkdf(nbKey, 'epeaky notebook index key'),
    hkdf(nbKey, 'epeaky notebook index write'),
  ]);
  return { id: hex(id), key, write: hex(write) };
}

export function newPageRef() {
  return { id: hex(rand(32)), key: b64(rand(32)), write: hex(rand(32)) };
}

const aesKey = (key, usage) => subtle.importKey('raw', key, 'AES-GCM', false, [usage]);
const aad = (id) => enc.encode(`epeaky-note|${id}`);

// 12-byte IV, then AES-256-GCM of the JSON, bound to the item id.
export async function seal(key, id, obj) {
  const iv = rand(12);
  const ct = new Uint8Array(await subtle.encrypt({ name: 'AES-GCM', iv, additionalData: aad(id) }, await aesKey(key, 'encrypt'), enc.encode(JSON.stringify(obj))));
  const out = new Uint8Array(12 + ct.length);
  out.set(iv); out.set(ct, 12);
  return out;
}

export async function open(key, id, bytes) {
  if (bytes.length < 12 + 16) throw new Error('That page is too short to open.');
  const pt = await subtle.decrypt({ name: 'AES-GCM', iv: bytes.slice(0, 12), additionalData: aad(id) }, await aesKey(key, 'decrypt'), bytes.slice(12));
  return JSON.parse(dec.decode(pt));
}

// Recovery code: the key and 2 check bytes, Crockford base32, 55 characters in groups of 5.
const ALPHABET = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';
const BAD_CODE = 'That recovery key is not right: check each group.';

async function checkBytes(key) {
  return new Uint8Array(await subtle.digest('SHA-256', key)).slice(0, 2);
}

export async function recoveryCode(nbKey) {
  const data = new Uint8Array(34);
  data.set(nbKey); data.set(await checkBytes(nbKey), 32);
  let bits = ''; for (const x of data) bits += x.toString(2).padStart(8, '0');
  bits = bits.padEnd(275, '0');
  let s = '';
  for (let i = 0; i < 275; i += 5) s += ALPHABET[parseInt(bits.slice(i, i + 5), 2)];
  return s.match(/.{5}/g).join('-');
}

export async function fromRecoveryCode(text) {
  const s = String(text).toUpperCase().replace(/O/g, '0').replace(/[IL]/g, '1')
    .split('').filter((c) => ALPHABET.includes(c)).join('');
  if (s.length !== 55) throw new Error(BAD_CODE);
  let bits = ''; for (const c of s) bits += ALPHABET.indexOf(c).toString(2).padStart(5, '0');
  if (/1/.test(bits.slice(272))) throw new Error(BAD_CODE);
  const data = new Uint8Array(34);
  for (let i = 0; i < 34; i++) data[i] = parseInt(bits.slice(i * 8, i * 8 + 8), 2);
  const key = data.slice(0, 32);
  const check = await checkBytes(key);
  if (check[0] !== data[32] || check[1] !== data[33]) throw new Error(BAD_CODE);
  return key;
}

// The index: shelves and pages by id, the notebooks of this person's agents
// by the agent's device key ({ key: base64, at }), plus a list of ids that
// are gone for good.
export const emptyIndex = () => ({ v: 1, shelves: {}, pages: {}, agents: {}, gone: {} });

const stable = (v) => JSON.stringify(v, (_k, x) => (x && typeof x === 'object' && !Array.isArray(x)
  ? Object.fromEntries(Object.keys(x).sort().map((k) => [k, x[k]])) : x));

// The newest entry wins; for equal times the larger JSON wins, so every device lands on the same one.
function newer(a, b) {
  if (!a) return b;
  if (!b) return a;
  if (a.at !== b.at) return a.at > b.at ? a : b;
  return stable(a) >= stable(b) ? a : b;
}

function mergeEntries(a, b, gone) {
  const out = {};
  for (const id of new Set([...Object.keys(a || {}), ...Object.keys(b || {})])) {
    const e = newer(a?.[id], b?.[id]);
    if (id in gone && gone[id] >= e.at) continue;
    out[id] = structuredClone(e);
  }
  return out;
}

// A deletion is remembered a year: an index does not grow without end, and a
// device away longer than that may bring back what was deleted meanwhile.
const GONE_MS = 365 * 86_400_000;

export function mergeIndex(a, b, now = Date.now()) {
  const gone = {};
  for (const g of [a.gone, b.gone]) for (const [id, t] of Object.entries(g || {})) gone[id] = Math.max(gone[id] ?? t, t);
  // An index from a device older than agents' notebooks has no agents: merged as none.
  const out = {
    v: 1,
    shelves: mergeEntries(a.shelves, b.shelves, gone),
    pages: mergeEntries(a.pages, b.pages, gone),
    agents: mergeEntries(a.agents, b.agents, gone),
    gone: {},
  };
  for (const [id, t] of Object.entries(gone)) if (t >= now - GONE_MS) out.gone[id] = t;
  return out;
}

// Device linking: the new device offers a P-256 key; the old one seals the notebook key to it.
const ECDH = { name: 'ECDH', namedCurve: 'P-256' };

async function linkKey(priv, pub, usage) {
  const bits = await subtle.deriveBits({ name: 'ECDH', public: pub }, priv, 256);
  const base = await subtle.importKey('raw', bits, 'HKDF', false, ['deriveBits']);
  const raw = await subtle.deriveBits({ name: 'HKDF', hash: 'SHA-256', salt: new Uint8Array(0), info: enc.encode('epeaky notebook link') }, base, 256);
  return subtle.importKey('raw', raw, 'AES-GCM', false, [usage]);
}

const importPub = (b) => subtle.importKey('raw', unb64(b), ECDH, true, []);

export async function linkPair() {
  const p = await subtle.generateKey(ECDH, false, ['deriveBits']);
  return { priv: p.privateKey, pub: b64(new Uint8Array(await subtle.exportKey('raw', p.publicKey))) };
}

export async function linkSeal(peerPub, nbKey) {
  const eph = await subtle.generateKey(ECDH, false, ['deriveBits']);
  const k = await linkKey(eph.privateKey, await importPub(peerPub), 'encrypt');
  const iv = rand(12);
  const sealed = new Uint8Array(await subtle.encrypt({ name: 'AES-GCM', iv }, k, nbKey));
  return { eph: b64(new Uint8Array(await subtle.exportKey('raw', eph.publicKey))), iv: b64(iv), sealed: b64(sealed) };
}

export async function linkOpen(priv, box) {
  const k = await linkKey(priv, await importPub(box.eph), 'decrypt');
  const nbKey = new Uint8Array(await subtle.decrypt({ name: 'AES-GCM', iv: unb64(box.iv) }, k, unb64(box.sealed)));
  if (nbKey.length !== 32) throw new Error('That is not a notebook key.');
  return nbKey;
}
