import QRCode from 'qrcode';
import { networkConfig } from './config.js';
import { steps, create, checkTerms, stopKeyLabel, paySummary, exactZec } from './create.js';
import { utcInput, scheduleRows } from './terms.js';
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
// A lock's refund address follows the beneficiary until it is edited. A
// grant's is the grantor's own: it starts empty.
const payout = $('payout'), refund = $('refund');
if (kind === 'lock') {
  let refundEdited = false;
  refund.addEventListener('input', () => { refundEdited = true; });
  payout.addEventListener('input', () => { if (!refundEdited) refund.value = payout.value; });
}

let entropy = null;
let keySaved = false;

function readForm() {
  const g = (id) => $(id).value.trim();
  if (kind === 'lock') return { amountZec: g('amount'), unlockAt: utcInput($('when').value), payout: g('payout'), refund: g('refund') };
  return { totalZec: g('amount'), releases: g('releases'), step: g('step'), firstAt: utcInput($('when').value), stoppable: $('stoppable').checked, entropy, payout: g('payout'), refund: g('refund') };
}

const rowsOf = (rows) => rows.flatMap(([k, v]) => [
  Object.assign(document.createElement('dt'), { textContent: k }),
  Object.assign(document.createElement('dd'), { textContent: v }),
]);

// The release dates in UTC, shown before Continue as the form is filled in.
function showSchedule() {
  const f = readForm();
  const rows = scheduleRows(kind === 'lock' ? { unlockAt: f.unlockAt } : { firstAt: f.firstAt, step: f.step, releases: f.releases });
  $('schedule').replaceChildren(...rowsOf(rows));
  $('schedule').hidden = rows.length === 0;
}
$('details').addEventListener('input', showSchedule);
$('details').addEventListener('change', showSchedule);
showSchedule();

// Before paying, say who can stop a grant (a lock's sentence is fixed in the page).
if (kind === 'vesting') {
  const stopNote = () => {
    $('stop-note').textContent = $('stoppable').checked
      ? 'You can stop it with the stop key; unreleased ZEC goes to your refund address.'
      : 'No one can stop this grant.';
  };
  $('stoppable').addEventListener('change', stopNote);
  stopNote();
}

// One create at a time: a second click while the node answers does nothing.
let busy = false;
const goButtons = () => [document.querySelector('#details button[type=submit]'), $('go'), $('go-words')].filter(Boolean);
let exact = '';

async function finish() {
  if (busy) return;
  busy = true;
  const was = goButtons().map((b) => b.disabled);
  goButtons().forEach((b) => { b.disabled = true; });
  err.textContent = '';
  try {
    const form = readForm();
    // Everything the pay step shows is worked out before the node is asked, so a
    // failure after it can never leave a half-drawn pay step.
    const summary = paySummary(kind, form);
    const out = await create(kind, form, { config, saveKey: async () => { if (!keySaved) throw new Error('Save the stop key first.'); } });
    $('details').hidden = true;
    if ($('key')) $('key').hidden = true;
    $('pay').hidden = false;
    // The link comes first; the way to pay shows once it is saved.
    $('link').textContent = new URL(out.link, location.href).href;
    exact = exactZec(out.total);
    $('pay-exact').textContent = `Pay exactly ${exact} ZEC`;
    $('summary').replaceChildren(...rowsOf(summary));
    $('uri').href = out.uri;
    $('uri').textContent = out.uri;
    $('address').textContent = out.address;
    QRCode.toCanvas($('qr'), out.uri, { width: 200, margin: 1, color: { dark: '#1f2428', light: '#f8f2e4' } });
    $('pay').scrollIntoView();
  } catch (e) {
    fail(e);
  } finally {
    busy = false;
    goButtons().forEach((b, i) => { b.disabled = was[i]; });
  }
}

$('details').addEventListener('submit', (ev) => {
  ev.preventDefault();
  if (busy) return;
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
    // One save at a time: a second click while the passkey prompt is open does nothing.
    if ($('save-key').disabled) return;
    $('save-key').disabled = true;
    try {
      const { synced } = await saveEntropy(entropy, stopKeyLabel({ ...readForm(), entropy }));
      err.textContent = '';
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
      $('save-key').disabled = false;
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

const copy = (btn, text, done) => btn.addEventListener('click', async () => {
  const label = btn.textContent;
  try {
    await navigator.clipboard.writeText(text());
    btn.textContent = 'Copied';
    setTimeout(() => { btn.textContent = label; }, 1500);
    done?.();
  } catch { /* no clipboard */ }
});
const showPayNow = () => { $('pay-now').hidden = !$('link-saved').checked; };
$('link-saved').addEventListener('change', showPayNow);
copy($('copy-link'), () => $('link').textContent, () => { $('link-saved').checked = true; showPayNow(); });
copy($('copy-amount'), () => exact);
copy($('copy-address'), () => $('address').textContent);
