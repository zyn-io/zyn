import QRCode from 'qrcode';
import { networkConfig } from './config.js';
import { steps, create, checkTerms, stopKeyLabel } from './create.js';
import { newEntropy, wordsOf } from './account.js';
import { passkeys, saveEntropy, stopKeyHost, WRONG_HOST } from './passkey.js';

const kind = document.body.dataset.kind;
const $ = (id) => document.getElementById(id);
const config = networkConfig('testnet');

// small "i" buttons open the bubble that follows them
document.querySelectorAll('.i').forEach((b) => {
  b.addEventListener('click', () => {
    const t = document.getElementById(b.dataset.tip);
    t.hidden = !t.hidden;
    b.setAttribute('aria-expanded', String(!t.hidden));
  });
});

const err = $('err');
const fail = (e) => { if (!e?.quiet || e.message) err.textContent = e?.message || String(e); };
const unixOf = (v) => {
  const t = new Date(v).getTime();
  return Number.isFinite(t) ? Math.floor(t / 1000) : 0;
};

// the refund address follows the beneficiary until it is edited
const payout = $('payout'), refund = $('refund');
let refundEdited = false;
refund.addEventListener('input', () => { refundEdited = true; });
payout.addEventListener('input', () => { if (!refundEdited) refund.value = payout.value; });

let entropy = null;
let keySaved = false;

function readForm() {
  const g = (id) => $(id).value.trim();
  if (kind === 'lock') return { amountZec: g('amount'), unlockAt: unixOf($('when').value), payout: g('payout'), refund: g('refund') };
  return { totalZec: g('amount'), releases: g('releases'), step: g('step'), firstAt: unixOf($('when').value), stoppable: $('stoppable').checked, entropy, payout: g('payout'), refund: g('refund') };
}

async function finish() {
  err.textContent = '';
  try {
    const out = await create(kind, readForm(), { config, saveKey: async () => { if (!keySaved) throw new Error('Save the stop key first.'); } });
    $('details').hidden = true;
    if ($('key')) $('key').hidden = true;
    $('pay').hidden = false;
    $('uri').href = out.uri;
    $('uri').textContent = out.uri;
    $('address').textContent = out.address;
    $('link').textContent = new URL(out.link, location.href).href;
    QRCode.toCanvas($('qr'), out.uri, { width: 200, margin: 1, color: { dark: '#1f2428', light: '#f8f2e4' } });
    $('pay').scrollIntoView();
  } catch (e) { fail(e); }
}

$('details').addEventListener('submit', (ev) => {
  ev.preventDefault();
  err.textContent = '';
  const stoppable = kind === 'vesting' && $('stoppable').checked;
  try { checkTerms(kind, readForm()); } catch (e) { return fail(e); }
  const plan = steps(kind, { stoppable, passkeysAvailable: passkeys() });
  if (plan.length === 2) return finish();
  entropy = entropy || newEntropy();
  $('details').hidden = true;
  $('key').hidden = false;
  const withKey = plan[1] === 'key';
  $('key-passkey').hidden = !withKey;
  $('key-words').hidden = withKey;
  if (!withKey) showWords();
  err.textContent = '';
});

function showWords() {
  const ol = $('word-list');
  ol.replaceChildren(...wordsOf(entropy).split(' ').map((w) => Object.assign(document.createElement('li'), { textContent: w })));
  $('words-box').hidden = false;
}

if ($('back')) {
  $('back').addEventListener('click', () => {
    err.textContent = '';
    $('key').hidden = true;
    $('details').hidden = false;
  });
}

// The words path: the 24 words, confirmed written down, are the stop key.
function useWords() {
  $('key-passkey').hidden = true;
  $('key-words').hidden = false;
  showWords();
}

if ($('save-key')) {
  $('save-key').addEventListener('click', async () => {
    err.textContent = '';
    // Only the real host can read a stop key back; elsewhere the words are the key.
    if (!stopKeyHost(location.hostname)) {
      err.textContent = WRONG_HOST;
      useWords();
      return;
    }
    try {
      const { synced } = await saveEntropy(entropy, stopKeyLabel({ ...readForm(), entropy }));
      $('save-key').disabled = true;
      $('key-saved').hidden = false;
      $('words-instead').hidden = true;
      if (synced) {
        keySaved = true;
        $('go').disabled = false;
        $('show-words').hidden = false;
      } else {
        // A passkey that does not sync is one device's copy: the words are needed too.
        $('key-local').hidden = false;
        showWords();
      }
    } catch (e) {
      fail(e);
      $('words-instead').hidden = false;
    }
  });
  $('wrote-words').addEventListener('change', () => { keySaved = $('wrote-words').checked; $('go').disabled = !keySaved; });
  $('words-instead').addEventListener('click', () => { err.textContent = ''; useWords(); });
  $('show-words').addEventListener('click', () => { showWords(); $('show-words').hidden = true; });
  $('saved-words').addEventListener('change', () => { keySaved = $('saved-words').checked; $('go-words').disabled = !keySaved; });
  $('go').addEventListener('click', finish);
  $('go-words').addEventListener('click', finish);
}

const copy = (btn, id) => btn.addEventListener('click', async () => {
  try { await navigator.clipboard.writeText($(id).textContent); btn.textContent = 'Copied'; setTimeout(() => { btn.textContent = 'Copy'; }, 1500); } catch { /* no clipboard */ }
});
copy($('copy-address'), 'address');
copy($('copy-link'), 'link');
