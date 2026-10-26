import { networkConfig } from './config.js';
import { loadLock, intakeStatus, stateText, canStop, scanLink, stop } from './view.js';
import { releaseRows } from './terms.js';
import { entropyFromPasskey, passkeys } from './passkey.js';
import { entropyOfWords } from './account.js';

const $ = (id) => document.getElementById(id);
const config = networkConfig('testnet');
const id = location.hash.slice(1);
const POLL_MS = 30_000;
let timer = null;

const err = $('err');
const fail = (e) => { if (!e?.quiet || e.message) err.textContent = e?.message || String(e); };

function show(s) {
  const found = !!s;
  $('waiting').hidden = found;
  $('found').hidden = !found;
  if (!found) return;
  $('rows').replaceChildren(...releaseRows(s, Math.floor(Date.now() / 1000)).flatMap(([k, v]) => {
    const dt = Object.assign(document.createElement('dt'), { textContent: k });
    const dd = Object.assign(document.createElement('dd'), { textContent: k === 'State' ? stateText(s) : v });
    return [dt, dd];
  }));
  $('scan').href = scanLink(id);
  $('stop').hidden = !canStop(s);
  if (!canStop(s)) $('stop-panel').hidden = true;
}

const stopPolling = () => { if (timer) { clearInterval(timer); timer = null; } };

/// Whether polling is over: the lock was found, or the payment was sent back.
async function refresh() {
  try {
    const s = await loadLock(config, id);
    show(s);
    if (s) { stopPolling(); return true; }
    if ((await intakeStatus(config, id)) === 'returned') {
      $('waiting').hidden = true;
      $('returned').hidden = false;
      stopPolling();
      return true;
    }
    return false;
  } catch (e) {
    fail(e);
    return false;
  }
}

const hasPasskeys = passkeys();

$('stop').addEventListener('click', () => {
  err.textContent = '';
  $('stop-panel').hidden = false;
  $('stop-passkey').hidden = !hasPasskeys;
  $('use-words').hidden = !hasPasskeys;
  $('words-form').hidden = hasPasskeys;
  $('stop').hidden = true;
});
$('use-words').addEventListener('click', () => { $('words-form').hidden = false; $('use-words').hidden = true; });
$('stop-cancel').addEventListener('click', () => { $('stop-panel').hidden = true; $('stop').hidden = false; err.textContent = ''; });

async function doStop(getEntropy) {
  err.textContent = '';
  try {
    const entropy = await getEntropy();
    await stop(config, entropy, id);
    $('stop-panel').hidden = true;
    await refresh();
  } catch (e) { fail(e); }
}
$('stop-passkey').addEventListener('click', () => doStop(() => entropyFromPasskey()));
$('stop-words').addEventListener('click', () => doStop(async () => entropyOfWords($('words').value)));

if (!/^[0-9a-f]{64}$/.test(id)) {
  $('waiting').hidden = true;
  err.textContent = 'This link has no lock in it.';
} else if (!(await refresh())) {
  $('waiting').hidden = false;
  timer = setInterval(refresh, POLL_MS);
}
