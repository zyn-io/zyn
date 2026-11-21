import test from 'node:test';
import assert from 'node:assert/strict';
import { newEntropy, wordsOf, identityOf, entropyOfWords } from '../src/account.js';

test('words round-trip to the same entropy and the same account', () => {
  const e = newEntropy();
  assert.equal(e.length, 32);
  const words = wordsOf(e);
  assert.equal(words.split(' ').length, 24);
  assert.deepEqual(entropyOfWords(words), e);
  assert.deepEqual(identityOf(e).account, identityOf(entropyOfWords(words)).account);
  assert.equal(identityOf(e).account.length, 32);
  assert.notDeepEqual(identityOf(newEntropy()).account, identityOf(e).account);
});

test('entropyOfWords refuses a phrase that is not 24 words', () => {
  assert.throws(() => entropyOfWords('abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about'));
});
