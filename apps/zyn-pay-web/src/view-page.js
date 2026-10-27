import { networkConfig } from './config.js';
import { loadLock, intakeStatus, stateText, canStop, scanLink, stop, findByStopKey, returnedText, WRONG_WORDS, WRONG_PASSKEY } from './view.js';
import { releaseRows, fundedNote, isLock } from './terms.js';
import { readLink } from './link.js';
import { entropyFromPasskey, passkeys } from './passkey.js';
import { entropyOfWords } from './account.js';

const $ = (id) => document.getElementById(id);
const config = networkConfig('testnet');
const link = readLink(location.hash);
const id = link?.id;
// A found grant's link opens here too: a new fragment is a new page.
addEventListener('hashchange', () => location.reload());
const POLL_MS = 30_000;
let timer = null;

const err = $('err');
const fail = (e) => { if (!e?.quiet || e.message) err.textContent = e?.message || String(e); };

// A lock or a grant: the link says so until the schedule is found (a grant's
// link names its releases or its stop key), then the schedule's terms do.
function name(noun) {
  $('title').textContent = document.title = noun === 'lock' ? 'Lock details' : 'Grant details';
  $('returned').textContent = returnedText(noun);
}
if (link) name(link.planned != null || link.payer != null ? 'grant' : 'lock');

function show(s) {
  const found = !!s;
  if (found) name(isLock(s) ? 'lock' : 'grant');
  $('waiting').hidden = found;
  $('found').hidden = !found;
  if (!found) return;
  $('rows').replaceChildren(...releaseRows(s, Math.floor(Date.now() / 1000)).flatMap(([k, v]) => {
    const dt = Object.assign(document.createElement('dt'), { textContent: k });
    const dd = Object.assign(document.createElement('dd'), { textContent: k === 'State' ? stateText(s) : v });
    return [dt, dd];
  }));
  const note = fundedNote(s, link.planned);
  $('partial').textContent = note || '';
  $('partial').hidden = !note;
  $('scan').href = scanLink(id);
  $('stop').hidden = !canStop(s);
  if (!canStop(s)) $('stop-panel').hidden = true;
}

const stopPolling = () => { if (timer) { clearInterval(timer); timer = null; } };

/// Whether polling is over: the lock was found, or the payment was sent back or kept.
async function refresh() {
  try {
    const s = await loadLock(config, id);
    show(s);
    if (s) { stopPolling(); return true; }
    const state = await intakeStatus(config, id);
    if (state === 'returned' || state === 'kept') {
      $('waiting').hidden = true;
      $(state).hidden = false;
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

let stopping = false;
async function doStop(getEntropy, wrongKey) {
  if (stopping) return;
  stopping = true;
  err.textContent = '';
  try {
    const entropy = await getEntropy();
    await stop(config, entropy, id, { payer: link.payer, wrongKey });
    $('stop-panel').hidden = true;
    await refresh();
  } catch (e) { fail(e); } finally { stopping = false; }
}
$('stop-passkey').addEventListener('click', () => doStop(() => entropyFromPasskey(), WRONG_PASSKEY));
$('stop-words').addEventListener('click', () => doStop(async () => entropyOfWords($('words').value), WRONG_WORDS));

// Find with stop key: the grants this key can stop, as links.
$('find-passkey').hidden = !hasPasskeys;
$('find-use-words').hidden = !hasPasskeys;
$('find-words-form').hidden = hasPasskeys;
$('find-use-words').addEventListener('click', () => { $('find-words-form').hidden = false; $('find-use-words').hidden = true; });
async function doFind(getEntropy) {
  err.textContent = '';
  $('find-none').hidden = true;
  $('find-list').hidden = true;
  try {
    const links = await findByStopKey(config, await getEntropy());
    $('find-list').replaceChildren(...links.map((l) => {
      const a = Object.assign(document.createElement('a'), { href: l, textContent: new URL(l, location.href).href });
      const li = document.createElement('li');
      li.append(a);
      return li;
    }));
    $('find-list').hidden = links.length === 0;
    $('find-none').hidden = links.length > 0;
  } catch (e) { fail(e); }
}
$('find-passkey').addEventListener('click', () => doFind(() => entropyFromPasskey()));
$('find-go').addEventListener('click', () => doFind(async () => entropyOfWords($('find-words').value)));

if (!link) {
  // No grant in the link: this is the page that finds them.
  $('title').textContent = document.title = 'Find with stop key';
  $('waiting').hidden = true;
  $('find').hidden = false;
  if (location.hash.length > 1) err.textContent = 'This link has no lock in it.';
} else if (!(await refresh())) {
  $('waiting').hidden = false;
  timer = setInterval(refresh, POLL_MS);
}
