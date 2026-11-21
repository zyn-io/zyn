import { entropyToMnemonic, mnemonicToEntropy } from '@scure/bip39';
import { wordlist } from '@scure/bip39/wordlists/english.js';
import { deriveIdentity } from '../../nap-web/src/core.js';

/// 32 random bytes: the hidden account's whole secret, kept in a passkey.
export const newEntropy = () => crypto.getRandomValues(new Uint8Array(32));

export const wordsOf = (entropy) => entropyToMnemonic(entropy, wordlist);

/// The Zyn identity (`.account` is the account bytes) these 32 bytes make.
export const identityOf = (entropy) => deriveIdentity(wordsOf(entropy));

export function entropyOfWords(words) {
  const text = String(words).trim().toLowerCase().split(/\s+/).join(' ');
  if (text.split(' ').length !== 24) throw new Error('A recovery phrase is 24 words.');
  try {
    return mnemonicToEntropy(text, wordlist);
  } catch {
    throw new Error('That recovery phrase is not valid.');
  }
}
