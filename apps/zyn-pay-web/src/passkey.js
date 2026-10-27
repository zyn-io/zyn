// The vesting grant's hidden account, kept in a passkey: the 32-byte entropy is
// the passkey's user id, which the password manager gives only to this site
// after the holder unlocks it. Nothing of it goes to a server, and the
// passkey's signature is never checked.

const quiet = (m) => Object.assign(new Error(m), { quiet: true });
const cancelled = (e) => e?.name === 'NotAllowedError' || e?.name === 'AbortError';

/// Whether this browser makes passkeys here.
export const passkeys = () => typeof PublicKeyCredential !== 'undefined' && globalThis.isSecureContext === true && !!navigator.credentials?.create;

/// The hosts a stop key may be saved on: the pay host itself, or a local build.
/// A passkey saved under any other host is one the real pages can never read back.
const HOSTS = new Set(['pay.zyn-network.com', 'localhost', '127.0.0.1']);

/// The relying party is the page's own host, never the parent domain: a
/// passkey's user id (the stop key) is given to every origin of its relying
/// party, so only pay.zyn-network.com can ask for it, not another Zyn site.
export const rpId = (hostname) => hostname;

export const stopKeyHost = (hostname) => HOSTS.has(hostname);

export const WRONG_HOST = 'Open this page at pay.zyn-network.com to save a stop key.';

/// A passkey holding `entropy`. Saving again for the same entropy replaces it (same site, same user id).
export async function saveEntropy(entropy, label, creds = navigator.credentials) {
  if (!(entropy instanceof Uint8Array) || entropy.length !== 32) throw new Error('There is no account to save.');
  if (!stopKeyHost(location.hostname)) throw new Error(WRONG_HOST);
  try {
    await creds.create({
      publicKey: {
        rp: { id: rpId(location.hostname), name: 'Zyn' },
        user: { id: entropy, name: label, displayName: label },
        challenge: crypto.getRandomValues(new Uint8Array(32)),
        pubKeyCredParams: [{ type: 'public-key', alg: -7 }, { type: 'public-key', alg: -257 }],
        authenticatorSelection: { residentKey: 'required', requireResidentKey: true, userVerification: 'required' },
        attestation: 'none',
      },
    });
  } catch (e) {
    if (cancelled(e)) throw quiet('Not saved.');
    throw e;
  }
}

/// The 32 bytes in the passkey the holder picks.
export async function entropyFromPasskey(creds = navigator.credentials) {
  let c;
  try {
    c = await creds.get({ publicKey: { rpId: rpId(location.hostname), challenge: crypto.getRandomValues(new Uint8Array(32)), userVerification: 'required' } });
  } catch (e) {
    if (cancelled(e)) throw quiet('Not entered.');
    throw e;
  }
  const id = c?.response?.userHandle ? new Uint8Array(c.response.userHandle) : null;
  if (!id || id.length !== 32) throw new Error('That passkey holds no account for Zyn.');
  return id;
}
