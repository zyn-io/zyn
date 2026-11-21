// Where Nap may send a chain read, a signed frame or a witness request
// (WAL-12): https only, or plain http to this device itself. A witness
// request carries each note's opening (asset, amount, owner, nonce), and a
// lock proof is asked by its opening too, so on plain http anyone on the
// network would read them.

const LOCAL = /^(localhost|127(\.\d{1,3}){3}|\[::1\])$/i;

/// Whether `hostname` (as `URL` gives it) is this device.
export const isLocalHost = (hostname) => LOCAL.test(String(hostname || ''));

/// `url` resolved against the page, refused unless https, or http to this
/// device. Throws a plain sentence naming `what`.
export function checkedUrl(url, what = 'That address') {
  let u;
  try { u = new URL(String(url), globalThis.location?.href); } catch { throw new Error(`${what} is not a web address`); }
  if (u.username || u.password) throw new Error(`${what} may not carry a name or password`);
  if (u.protocol === 'https:') return u;
  if (u.protocol === 'http:' && isLocalHost(u.hostname)) return u;
  throw new Error(`${what} must start with https:// (plain http:// only to this device)`);
}
