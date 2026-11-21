// The Notebook screen: shelves, tags, search, the backlog and the bin beside
// a page, read as Markdown or written in a plain text box. It works on
// den.notebook (notebook.js), which keeps every change on this device before
// the den gets it sealed, or on one of this member's agents' notebooks, picked
// in the switcher at the top; this file only draws it and asks it to change.
import { Notebook } from './notebook.js';
import { parse, render, checks } from './notebook-md.js';
import { layout, zip, LiveFolder, clean, unique } from './notebook-folder.js';
import { recoveryCode } from './notebook-core.js';
import { passkeys, saveNotebookKey, notebookKeyFromPasskey } from './passkey.js';

export const DISCLOSE = 'The den cannot read your notebook and cannot open it for you. If you lose every device and have no recovery key, your notebook is gone.';
const WHO_CAN = 'Anyone with this code, or with your passkeys once it is saved there, and a way into this den can read your notebook.';
// Why changes wait on this device, behind the status line's "i".
const REASON = {
  quota: 'This device has made as many notebook changes today as the den allows. They are kept here and go up when the day\'s limit resets.',
  full: 'The den\'s store is full. Your changes are kept here and go up once its host makes room.',
  unsent: 'The den cannot be reached now, or did not take a change. It is kept here and goes up on the next try.',
};
const ELSEWHERE = 'The notebook is open in another tab.';
const WAITING = 'A notebook from your other device is waiting; it opens when this tab has the notebook.';
const GONE = 'The den no longer has this notebook: the agent has a new key, or it was deleted. Pages kept on this device stay here.';
// What a tab that does not hold the notebook cannot do (notebook.js hold).
const WRITES = '[data-nb="new-page"], [data-nb="new-shelf"], [data-nb="recover"], [data-nb="folder"], [data-nb="edit"], [data-nb="tags"], [data-nb="move"], [data-nb="bin-page"], [data-restore], [data-restore-version], [data-shelf-acts], .nb-body input[type="checkbox"], .nb-backlog input[type="checkbox"]';
const FOLDER_TIP = 'Pages are written there as Markdown files, a folder for each shelf, with tags in each page\'s front matter. A file you change there is not read back: your version is kept beside the page as “(edited in folder)”.';
const BACK = '<svg viewBox="0 0 16 16" aria-hidden="true"><path d="M10 2.5 4.5 8l5.5 5.5" fill="none" stroke="currentColor" stroke-width="1.6"/></svg>';
const CARET = '<svg class="caret" viewBox="0 0 10 10" aria-hidden="true"><path d="M3 1.5 6.5 5 3 8.5" fill="none" stroke="currentColor" stroke-width="1.4"/></svg>';

const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const tip = (text) => `<button class="tip" type="button" aria-expanded="false" aria-label="Explain" data-tip="${esc(text)}">i</button>`;
const when = (t) => new Date(t).toLocaleString([], { day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit' });
const size = (n) => (n > 1048576 ? `${(n / 1048576).toFixed(1)} MB` : `${Math.max(1, Math.round(n / 1024))} KB`);
const day = (d = new Date()) => `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
/// Tags as typed: separated by commas, a leading "#" dropped, each once.
const tagsOf = (s) => [...new Set(String(s).split(',').map((t) => t.trim().replace(/^#+/, '').trim()).filter(Boolean))];

/// The "i" bubbles: what needs explaining opens under the line it explains.
function bubbles(host) {
  host.addEventListener('click', (e) => {
    const b = e.target.closest('.tip[data-tip]');
    if (!b) return;
    const open = b.getAttribute('aria-expanded') === 'true';
    b.setAttribute('aria-expanded', String(!open));
    const line = b.closest('p, div, li');
    if (line.nextElementSibling?.classList.contains('bubble')) line.nextElementSibling.remove();
    if (!open) {
      const p = document.createElement('p');
      p.className = 'bubble';
      p.textContent = b.dataset.tip;
      line.after(p);
    }
  });
}

/// root: the empty #notebook section. phone: the page's phone media query.
/// ask: den-ui's dialog. denName(): the den's name, for the export's file name.
export function mountNotebook(den, root, { phone, ask, denName = () => location.hostname }) {
  // The person's own notebook; the one in front is it or one of their agents'.
  // The recovery key, the folder and the recovery prompt are only ever own's.
  const own = den.notebook;
  let nbook = own;
  const agentBooks = new Map(); // agent device key → its notebook, opened on this page
  const kept = new Map(); // prefix → { trouble, troubleId } of a notebook not in front
  let shown = false;
  let openId = null; // the page in front
  let editing = false;
  let binView = false;
  let backlogView = false;
  let items = []; // the backlog as drawn
  const ticked = new Set(); // `${page}:${n}` ticked in the backlog view: shown until it is left
  let tag = null; // the tag chip pressed
  let query = '';
  let trouble = null; // 'quota' | 'full' | 'unsent' | 'large' until everything is on the den again
  let troubleId = null; // for 'large': the item the den would not take
  let lastStatus = null;
  let promptedFor = null; // the notebook (its index id) the recovery prompt was shown for this session
  const folded = new Set();
  // The editor's changes, saved one at a time, the newest last; never dropped:
  // one this device could not keep stays pending and is tried again.
  let pending = null; // { id, title, text }: the editor as it is
  let saving = null;
  let tried = null; // the last write asked of the notebook, kept or not
  let localTrouble = null; // why this device could not keep the editor's last words
  let retryTimer;
  // What the editor shows as the page: what it loaded or last saved. A page
  // that no longer matches it was changed elsewhere, and the editor's words go
  // beside it instead of over it.
  let editorBase = null; // { id, title, text }
  const copyFor = new Map(); // page id → its "(copy from this device)" page, made from this editor

  root.classList.add('notebook');
  root.innerHTML = `<div class="nb-list">
      <header class="nb-head"><h2>Notebook</h2><p class="nb-status" data-nb="status" role="status" aria-live="polite"></p></header>
      <nav class="nb-books" aria-label="Notebooks" hidden></nav>
      <p class="nb-say" role="status" aria-live="polite" hidden></p>
      <div class="nb-search"><label class="visually-hidden" for="nb-search">Search</label><input id="nb-search" type="search" placeholder="Search" data-nb="search" autocomplete="off" /></div>
      <div class="nb-acts"><button type="button" class="mini" data-nb="new-page">New page</button><button type="button" class="mini ghost" data-nb="new-shelf">New shelf</button><button type="button" class="mini ghost" data-nb="recover">Open with a recovery key</button><button type="button" class="mini ghost" data-nb="backlog" aria-pressed="false">Backlog</button></div>
      <div class="nb-tags"></div>
      <nav class="nb-tree" aria-label="Shelves"></nav>
      <div class="nb-foot">
        <button type="button" class="mini ghost" data-nb="bin" aria-pressed="false">Bin</button>
        <button type="button" class="mini ghost" data-nb="folder" hidden>Keep a folder</button>
        <button type="button" class="mini ghost" data-nb="export">Export</button>
        <button type="button" class="mini ghost" data-nb="key">Recovery key</button>
        <p class="nb-folder" hidden>Kept in a folder on this computer.${tip(FOLDER_TIP)}</p>
      </div>
    </div>
    <article class="nb-page" aria-label="Page"></article>`;
  const $ = (s) => root.querySelector(s);
  const list = $('.nb-list');
  const tree = $('.nb-tree');
  const page = $('.nb-page');
  bubbles(root);

  // Dialogs of its own: the recovery key, and a list to pick from.
  const dialogs = root.closest('main') || document.body;
  dialogs.insertAdjacentHTML('beforeend', `<dialog class="dlg" id="nb-key" aria-labelledby="nb-key-h">
      <form class="nb-key">
        <h2 id="nb-key-h">Recovery key</h2>
        <p class="nb-disclose">${esc(DISCLOSE)}</p>
        <p class="nb-key-none" hidden>This device has no notebook yet.</p>
        <div class="row nb-key-acts"><button type="button" class="act small" data-nb="save-passkey">Save to a passkey</button><button type="button" class="act ghost small" data-nb="show-code">Show the code</button></div>
        <label class="field nb-code-field" hidden><span>Code</span><textarea class="nb-code" rows="2" readonly autocomplete="off" spellcheck="false"></textarea></label>
        <p class="nb-who">${esc(WHO_CAN)}</p>
        <p class="nb-key-out" role="status"></p>
        <div class="row"><button type="button" class="act ghost small" data-nb="recover-other">Open with a recovery key</button><button type="button" class="act ghost small" data-close>Close</button></div>
      </form>
    </dialog>
    <dialog class="dlg" id="nb-pick">
      <form><h2>—</h2><div class="nb-pick-list"></div><div class="row"><button type="button" class="act ghost small" data-close>Cancel</button></div></form>
    </dialog>`);
  const keyBox = document.getElementById('nb-key');
  const pickBox = document.getElementById('nb-pick');
  keyBox.querySelector('form').onsubmit = (e) => e.preventDefault();
  pickBox.querySelector('form').onsubmit = (e) => e.preventDefault();

  let sayTimer;
  function say(t, bad = false) {
    const p = $('.nb-say');
    p.textContent = t || '';
    p.hidden = !t;
    p.classList.toggle('bad', bad);
    clearTimeout(sayTimer);
    if (t) sayTimer = setTimeout(() => { p.hidden = true; }, 8000);
  }
  const fail = (e) => say(e?.message || String(e), !e?.quiet);

  // ---- The status line ------------------------------------------------------

  /// Why a change waits: the den's limit for one item, or REASON.
  function why() {
    if (trouble !== 'large') return REASON[trouble] || REASON.unsent;
    if (troubleId === nbook.ix?.id) return 'The notebook\'s index is too large for the den.';
    const mb = Number.isFinite(nbook.max) ? `${+(nbook.max / 1e6).toFixed(1)} MB` : '1 MB';
    const title = nbook.index.pages[troubleId]?.title;
    return `This page is too large for the den (${mb}).${title ? ` “${title}”` : ''}`;
  }

  function drawStatus() {
    const s = nbook.readOnly ? `elsewhere:${nbook.pending}` : !nbook.nbKey ? '' : nbook.vanished ? `gone:${nbook.prefix}` : localTrouble ? `local:${localTrouble}` : trouble ? `kept:${trouble}:${troubleId}` : nbook.unsent() || pending ? 'saving' : 'saved';
    if (s === lastStatus) return;
    lastStatus = s;
    const p = $('.nb-status');
    if (p.nextElementSibling?.classList.contains('bubble')) p.nextElementSibling.remove();
    p.classList.toggle('bad', !nbook.readOnly && !!(trouble || localTrouble));
    p.innerHTML = nbook.readOnly ? esc(nbook.pending ? `${ELSEWHERE} ${WAITING}` : ELSEWHERE)
      : s.startsWith('gone:') ? `Not on the den any more${tip(GONE)}`
      : localTrouble ? `Not saved on this device yet${tip(`This device could not keep the last change (${localTrouble}). The editor keeps your words and tries again every few seconds; keep this page open.`)}`
      : trouble ? `Kept on this device; not on the den yet${tip(why())}` : s === 'saving' ? 'Saving…' : s === 'saved' ? 'Saved' : '';
  }

  /// In a tab that does not hold the notebook: nothing that writes can be pressed.
  function drawLock() {
    const ro = nbook.readOnly;
    root.classList.toggle('nb-readonly', ro);
    for (const b of root.querySelectorAll(WRITES)) b.disabled = ro;
    for (const r of root.querySelectorAll('[draggable]')) r.draggable = !ro;
  }

  // ---- The list: shelves, pages, tags, search, the bin -------------------------

  const shelfName = (id) => nbook.index.shelves[id]?.name || 'Untitled';
  /// Where a page or shelf sits: a parent that is gone counts as the top.
  const placeOf = (id) => (id !== null && nbook.index.shelves[id] ? id : null);
  function path(shelf) {
    const names = [];
    for (let s = placeOf(shelf); s !== null && names.length < 32; s = placeOf(nbook.index.shelves[s].parent)) names.unshift(shelfName(s));
    return names.join(' / ');
  }

  function pageRow(p) {
    const drag = phone.matches ? '' : ' draggable="true"';
    return `<button type="button" class="nb-row" data-page="${esc(p.id)}"${drag}${p.id === openId ? ' aria-current="true"' : ''}>${esc(p.title || 'Untitled')}</button>`;
  }

  function drawTree() {
    const shelves = nbook.shelves();
    const pages = nbook.pages(tag === null ? {} : { tag });
    const hasPages = new Set();
    // With a tag pressed, only the shelves that lead to its pages.
    for (const p of pages) for (let s = placeOf(p.shelf); s !== null && !hasPages.has(s); s = placeOf(nbook.index.shelves[s].parent)) hasPages.add(s);
    const drag = phone.matches ? '' : ' draggable="true"';
    const walk = (parent) => {
      let out = '';
      for (const s of shelves.filter((x) => placeOf(x.parent) === parent)) {
        if (tag !== null && !hasPages.has(s.id)) continue;
        const open = !folded.has(s.id);
        out += `<div class="nb-shelf" data-shelf="${esc(s.id)}">
          <div class="nb-shelf-row"${drag}><button type="button" class="nb-fold" aria-expanded="${open}" aria-label="${open ? 'Fold' : 'Unfold'} ${esc(s.name)}">${CARET}</button><span class="nb-shelf-name">${esc(s.name || 'Untitled')}</span><button type="button" class="nb-more" data-shelf-acts="${esc(s.id)}" aria-label="Shelf ${esc(s.name)}">⋯</button></div>
          ${open ? `<div class="nb-kids">${walk(s.id)}</div>` : ''}
        </div>`;
      }
      return out + pages.filter((p) => placeOf(p.shelf) === parent).map(pageRow).join('');
    };
    const all = walk(null);
    tree.innerHTML = all || `<p class="none">${tag === null ? 'No pages yet.' : 'No page has this tag.'}</p>`;
  }

  function drawBin() {
    const binned = nbook.pages({ binned: true });
    tree.innerHTML = `<p class="nb-note">Pages in the Bin are deleted from the den 30 days after they were binned.</p>
      ${binned.length ? `<ul class="nb-binned">${binned.map((p) => `<li data-page="${esc(p.id)}"><span>${esc(p.title || 'Untitled')}</span><button type="button" class="mini" data-restore="${esc(p.id)}">Restore</button></li>`).join('')}</ul>` : '<p class="none">The Bin is empty.</p>'}`;
  }

  function drawFound() {
    const hits = nbook.search(query);
    tree.innerHTML = hits.length
      ? `<p class="nb-note">${hits.length} on this device</p>${hits.map((h) => `<button type="button" class="nb-row nb-hit" data-page="${esc(h.id)}"><b>${esc(h.title || 'Untitled')}</b><span>${esc(h.snippet)}</span></button>`).join('')}`
      : '<p class="none">No matches on this device.</p>';
  }

  /// Every open item of the notebook's pages (and those ticked here since the
  /// view opened), each with its box and a way to its page.
  let backlogDraw = 0;
  async function drawBacklog() {
    const nb = nbook;
    const run = ++backlogDraw;
    let all;
    try { all = await nb.backlog(); } catch (e) { all = e; }
    if (run !== backlogDraw || nb !== nbook || !backlogView) return;
    if (all instanceof Error) { tree.innerHTML = `<p class="none">${esc(all.message)}</p>`; return; }
    items = all.filter((i) => !i.done || ticked.has(`${i.page}:${i.n}`));
    tree.innerHTML = items.length
      ? `<ul class="nb-backlog">${items.map((i, k) => `<li><input type="checkbox" data-item="${k}" aria-label="Done: ${esc(i.text)}"${i.done ? ' checked' : ''} /><button type="button" class="nb-row nb-item" data-page="${esc(i.page)}"><b>${esc(i.text)}</b><span>${esc(i.title || 'Untitled')}</span></button></li>`).join('')}</ul>`
      : '<p class="none">No open items.</p>';
    drawLock();
  }

  /// An item ticked (or not) in the backlog, only while it is still the item
  /// drawn (notebook.js check); the list is drawn again either way.
  async function tickItem(box) {
    const i = items[Number(box.dataset.item)];
    const nb = nbook;
    if (!i) return;
    try {
      if (!await settle()) { box.checked = !box.checked; return unsaved(); }
      await nb[box.checked ? 'tick' : 'untick'](i.page, i.n, i.text);
      ticked.add(`${i.page}:${i.n}`);
    } catch (e) { box.checked = !box.checked; fail(e); }
    if (nb === nbook && openId === i.page && !editing) await drawPage();
    if (nb === nbook) drawList();
  }

  const agentName = (key) => den.nickFor(key) || `m-${key.slice(0, 20)}`;
  /// "My notebook" and each agent's, by its name, marked as an agent's (a
  /// nickname of "My notebook" cannot pass for the person's own); shown once
  /// there is an agent.
  function drawBooks() {
    const agents = own.agents();
    const front = nbook === own ? '' : nbook.agent;
    const box = $('.nb-books');
    box.hidden = !agents.length && nbook === own;
    const chip = (k, inner, label = '') => `<button type="button" class="nb-chip nb-book" data-book="${esc(k)}" aria-pressed="${k === front}"${label}>${inner}</button>`;
    box.innerHTML = [chip('', 'My notebook'), ...agents.map((a) => {
      const name = agentName(a.key);
      return chip(a.key, `<span class="nb-book-name">${esc(name)}</span> <span class="nb-book-tag">agent</span>`, ` aria-label="${esc(name)}, agent's notebook"`);
    })].join('');
    // The agent in front is no longer listed (removed here or on a linked device): own's, in front.
    const a = agents.find((x) => x.key === front);
    if (front && !a) showBook('').catch(fail);
    // The agent has a new key: its notebook opens with it.
    else if (a && a.nbKey !== nbook.given) agentBook(front).then(() => { drawList(); drawPage(); nbook.sync().catch(() => {}); }, fail);
  }

  /// An agent's notebook, opened here once and kept open: its own Web Lock,
  /// so one tab of this browser at a time writes it. A new key in own's
  /// index is taken by reading it again (load switches to the key given).
  function agentBook(key) {
    const a = own.agents().find((x) => x.key === key);
    if (!a) return Promise.resolve(null);
    let nb = agentBooks.get(key);
    if (!nb) {
      nb = new Notebook(den, { prefix: `nba:${key}:`, key: a.nbKey });
      nb.agent = key;
      nb.held = nb.hold(den.notebookLock);
      agentBooks.set(key, nb);
      addEventListener('pagehide', () => { nb.flush().catch(() => {}); });
    }
    // Read (again): the first time, with a new key, or after a load that failed.
    if (!nb.ready || nb.failed || nb.given !== a.nbKey) {
      nb.given = a.nbKey;
      nb.failed = false;
      nb.ready = Promise.all([nb.held, nb.ready?.catch(() => {})]).then(() => nb.serial(() => nb.load()))
        .catch((e) => { nb.failed = true; throw e; });
    }
    return nb.ready.then(() => nb);
  }

  /// Another notebook in front: the editor's words kept first, in the one
  /// they belong to; what the list showed starts again.
  let switching = 0;
  async function showBook(key) {
    const run = ++switching;
    const to = key ? await agentBook(key) : own;
    if (!to || to === nbook || run !== switching) return;
    if (!await settle()) return unsaved();
    if (run !== switching) return;
    kept.set(nbook.prefix, { trouble, troubleId });
    ({ trouble = null, troubleId = null } = kept.get(to.prefix) || {});
    nbook = to;
    binView = backlogView = false;
    tag = editorBase = tried = lastStatus = null;
    query = $('#nb-search').value = '';
    for (const x of [copyFor, folded, ticked]) x.clear();
    say('');
    if (history.state?.den === 'nb-page') history.back();
    closePage();
    drawFolder();
    if (to.nbKey) { to.sync().catch(() => {}); warm(); }
  }

  function drawList() {
    const has = !!nbook.nbKey;
    root.classList.toggle('nb-empty', !has);
    drawBooks();
    $('[data-nb="new-shelf"]').hidden = !has;
    $('[data-nb="recover"]').hidden = has;
    $('[data-nb="backlog"]').hidden = !has;
    $('[data-nb="key"]').hidden = nbook !== own;
    $('.nb-search').hidden = !has;
    $('.nb-foot').hidden = !has;
    const tags = nbook.tags();
    if (tag !== null && !tags.includes(tag)) tag = null;
    $('.nb-tags').innerHTML = tags.map((t) => `<button type="button" class="nb-chip" data-tag="${esc(t)}" aria-pressed="${t === tag}">${esc(t)}</button>`).join('');
    $('.nb-tags').hidden = !tags.length || binView || backlogView || !!query;
    $('[data-nb="bin"]').setAttribute('aria-pressed', String(binView));
    $('[data-nb="backlog"]').setAttribute('aria-pressed', String(backlogView));
    if (!has) tree.innerHTML = '';
    else if (binView) drawBin();
    else if (query) drawFound();
    else if (backlogView) drawBacklog();
    else drawTree();
    drawStatus();
    drawLock();
  }

  // ---- A page ---------------------------------------------------------------

  /// Waits for the editor's changes to be kept on this device: false when
  /// this device could not keep them (they stay pending and are tried again).
  async function settle() {
    while (pending || saving) {
      if (await runSaves() === false) return false;
    }
    return true;
  }

  /// The editor, as it is now, to be saved.
  function queueSave() {
    const text = $('.nb-text');
    const title = $('.nb-title-in');
    if (!openId || !editing || !text || !title) return;
    pending = { id: openId, title: title.value, text: text.value };
    runSaves();
  }

  function runSaves() {
    if (saving || !pending) return saving;
    saving = (async () => {
      try {
        while (pending) {
          const job = pending;
          await saveOne(job);
          if (pending === job) pending = null;
        }
        localTrouble = null;
        return true;
      } catch (e) {
        localTrouble = e?.message || String(e);
        clearTimeout(retryTimer);
        retryTimer = setTimeout(runSaves, 3000);
        return false;
      }
    })().finally(() => {
      saving = null;
      drawStatus();
      // A change that came while saving: the editor follows it now.
      if (!pending && !localTrouble) followEditor({ what: 'changed' }).catch(fail);
    });
    return saving;
  }

  const same = (x, id, p) => !!x && x.id === id && x.title === p.title && x.text === p.text;

  /// One save of the editor. The page still as the editor last saw it (or as
  /// this editor last wrote it): the editor's words go on it. Changed
  /// elsewhere since (another device, or the den kept another device's text):
  /// they go to "<title> (copy from this device)" beside it, and the editor
  /// shows the page as it now is.
  async function saveOne(job) {
    const { id, title, text } = job;
    const e = nbook.index.pages[id];
    const now = e ? await nbook.read(id) : null;
    if (now && (same(editorBase, id, now) || same(tried, id, now))) {
      if (same(editorBase, id, now) && same(editorBase, id, job)) return;
      tried = { id, title, text };
      await nbook.edit(id, { title, text });
      editorBase = { id, title, text };
      tried = null;
      return;
    }
    if (now && now.title === title && now.text === text) { editorBase = { id, title, text }; return; }
    // Changed under the editor, which holds no words of its own since: it just shows the page.
    if (now && same(editorBase, id, job)) { refill(id, now); return; }
    // Changed under the editor: its words beside it, in a copy. One copy per
    // time this happens (reused only until the editor shows the page again),
    // so words kept in an earlier copy are never written over.
    const into = (j) => ({ title: [j.title, '(copy from this device)'].filter(Boolean).join(' '), text: j.text });
    tried = null;
    let to = copyFor.get(id);
    if (to && nbook.index.pages[to] && !nbook.index.pages[to].binned) await nbook.edit(to, into(job));
    else {
      to = await nbook.newPage({ ...into(job), shelf: e?.shelf ?? null, tags: now?.tags || e?.tags || [] });
      copyFor.set(id, to);
    }
    // Words typed while that copy was written go there too, each pending until it is kept.
    while (pending && pending !== job && pending.id === id) {
      const later = pending;
      await nbook.edit(to, into(later));
      if (pending === later) pending = null;
    }
    if (!now) {
      // The page itself is gone: the editor goes on in its copy.
      const c = await nbook.read(to);
      copyFor.delete(id);
      if (openId === id) openId = to;
      editorBase = { id: to, title: c.title, text: c.text };
      if (openId === to && editing && $('.nb-title-in')) $('.nb-title-in').value = c.title;
    } else refill(id, now);
    say('This page was changed on another device first. Your words are kept beside it in “(copy from this device)”; the editor shows the page as it is now.');
    drawList();
  }

  /// The editor shows the page as it is; a divergence after this gets a copy of its own.
  function refill(id, p) {
    editorBase = { id, title: p.title, text: p.text };
    copyFor.delete(id);
    if (openId === id && editing && $('.nb-text')) { $('.nb-text').value = p.text; $('.nb-title-in').value = p.title; }
  }

  /// The page changed while the editor is open: with nothing unsaved in the
  /// editor, it shows the new text; with words unsaved, the next save puts
  /// them beside the page (saveOne).
  async function followEditor(d) {
    if (!editing || !openId) return;
    if (d.what === 'conflict' && d.page && d.page === openId) {
      if (nbook.index.pages[openId]) {
        // The copy notebook.js made holds what this device sent. Words the
        // editor holds beyond that go into the same copy; with none, the
        // editor just shows the page (below).
        const t = $('.nb-text');
        const ti = $('.nb-title-in');
        // An editor not drawn yet holds nothing unsaved: drawPage fills it with the page.
        if (t && (saving || pending || !editorBase || t.value !== editorBase.text || ti.value !== editorBase.title)) copyFor.set(openId, d.id);
      } else {
        // The den refused the page outright: its copy is the page now.
        openId = d.id;
        if (pending?.id === d.page) pending = { ...pending, id: d.id };
        const c = await nbook.read(d.id).catch(() => null);
        if (c) {
          editorBase = { id: d.id, title: c.title, text: c.text };
          if (!pending && $('.nb-text')) { $('.nb-text').value = c.text; $('.nb-title-in').value = c.title; }
        }
        return;
      }
    }
    if (saving || pending) return;
    const id = openId;
    const p = await nbook.read(id).catch(() => null);
    const text = $('.nb-text');
    const title = $('.nb-title-in');
    if (!p || id !== openId || !editing || saving || pending || !text || !title || editorBase?.id !== id) return;
    if (text.value !== editorBase.text || title.value !== editorBase.title) return;
    if (p.text === editorBase.text && p.title === editorBase.title) return;
    refill(id, p);
    say('This page was changed on another device. The editor shows its text now.');
  }

  function drawBody(box, text) {
    box.replaceChildren();
    if (!String(text).trim()) { box.innerHTML = '<p class="none">Empty. Choose Edit to write.</p>'; return; }
    try {
      box.append(render(parse(text), document, openTitled));
      // Each box carries the item it was drawn for: a tick on a page changed since is refused.
      const items = checks(text);
      for (const c of box.querySelectorAll('input[type="checkbox"][data-n]')) c.dataset.text = items[Number(c.dataset.n)]?.text ?? '';
    } catch {
      // Markdown too deep to draw (a long run of ">"): the words as they are.
      box.replaceChildren();
      box.classList.add('nb-plain');
      box.textContent = text;
    }
  }

  /// soft: only when the page changed (another device, a sync), so an open
  /// Versions list stays open through a save.
  let drawnKey = '';
  async function drawPage(soft = false) {
    if (!openId) {
      drawnKey = '';
      page.innerHTML = nbook.nbKey ? '<p class="none nb-none">Open a page from the list, or make one with New page.</p>' : '';
      return;
    }
    const id = openId;
    const e = nbook.index.pages[id];
    if (!e) { closePage(); return; }
    let p;
    try { p = await nbook.read(id); } catch (err) {
      if (id !== openId) return;
      page.innerHTML = `<header class="nb-page-head"><button type="button" class="nb-back" data-nb="back" aria-label="Notebook">${BACK}</button><h2 class="nb-title">${esc(e.title || 'Untitled')}</h2></header><p class="none">${esc(err.message)}</p>`;
      return;
    }
    if (id !== openId) return;
    const key = JSON.stringify([id, editing, p.title, p.text, p.tags, e.shelf]);
    if (soft && key === drawnKey) return;
    drawnKey = key;
    const where = [path(e.shelf), ...(p.tags || []).map((t) => `#${t}`)].filter(Boolean);
    page.innerHTML = `<header class="nb-page-head">
        <button type="button" class="nb-back" data-nb="back" aria-label="Notebook">${BACK}</button>
        ${editing ? '<label class="visually-hidden" for="nb-title-in">Title</label><input id="nb-title-in" class="nb-title-in" maxlength="300" placeholder="Title" autocomplete="off" />' : `<h2 class="nb-title">${esc(p.title || 'Untitled')}</h2>`}
      </header>
      <div class="nb-page-acts">
        <button type="button" class="mini" data-nb="edit">${editing ? 'Done' : 'Edit'}</button>
        <button type="button" class="mini ghost" data-nb="tags">Tags</button>
        <button type="button" class="mini ghost" data-nb="move">Move to…</button>
        <button type="button" class="mini ghost" data-nb="versions" aria-expanded="false">Versions</button>
        <button type="button" class="mini ghost" data-nb="bin-page" title="Move this page to the Bin">Bin</button>
      </div>
      ${where.length ? `<p class="nb-where">${where.map((w) => `<span>${esc(w)}</span>`).join('')}</p>` : ''}
      <section class="nb-versions" hidden></section>
      ${editing ? '<label class="visually-hidden" for="nb-text">Page</label><textarea id="nb-text" class="nb-text" spellcheck="true" placeholder="Write in Markdown: # a heading, - a list, - [ ] a checklist"></textarea>' : '<div class="nb-body"></div>'}`;
    if (editing) {
      $('.nb-title-in').value = p.title || '';
      $('.nb-text').value = p.text || '';
      editorBase = { id, title: p.title || '', text: p.text || '' };
      // The editor shows the page as it is: a divergence after this gets a copy of its own.
      copyFor.delete(id);
    } else drawBody($('.nb-body'), p.text || '');
    drawLock();
  }

  const unsaved = () => say('Not saved on this device yet. The editor keeps your words and tries again; keep this page open.', true);

  async function openPage(id, edit = false) {
    if (!await settle()) return unsaved();
    openId = id;
    editing = edit;
    root.classList.add('nb-reading');
    if (phone.matches && history.state?.den !== 'nb-page') history.pushState({ den: 'nb-page' }, '');
    drawList();
    await drawPage();
    if (edit) $('.nb-text')?.focus();
  }

  function closePage() {
    openId = null;
    editing = false;
    root.classList.remove('nb-reading');
    drawPage();
    if (shown) drawList();
  }

  function back() {
    if (pending || localTrouble) return unsaved();
    const wrote = editing;
    closePage();
    if (history.state?.den === 'nb-page') history.back();
    if (wrote) askForKey().catch(() => {});
  }
  // A page reloaded on a phone starts at the list, with nothing to go back to.
  if (history.state?.den === 'nb-page') history.replaceState(null, '');
  window.addEventListener('popstate', () => { if (root.classList.contains('nb-reading')) closePage(); });

  /// A [[Page]] link: the page with that title, if there is one.
  function openTitled(title) {
    const p = nbook.pages().find((x) => x.title.toLowerCase() === String(title).toLowerCase());
    if (p) openPage(p.id);
    else say(`No page is called “${title}”.`);
  }

  /// After the first change kept on this device (a page made, a change
  /// written, Done): the recovery key, before anything can be lost. Once per
  /// notebook key, until a key is saved; not mid-sentence in the editor.
  async function askForKey() {
    const id = own.ix?.id;
    if (nbook !== own || !id || promptedFor === id || own.readOnly || keyBox.open) return;
    if (await den.kv.get('nb:keyed')) return;
    promptedFor = id;
    recoveryKey();
  }

  async function done() {
    queueSave();
    if (!await settle()) return unsaved();
    editing = false;
    await drawPage();
    drawList();
    nbook.flush().catch(() => {});
    await askForKey();
  }

  /// A box ticked on the page: no change of words, so the page keeps its writer (by).
  /// Only the item the box was drawn for (notebook.js check refuses another).
  async function tick(n, text, done) {
    try {
      await settle();
      if (!checks((await nbook.read(openId)).text || '')[n]) say('That item is no longer on the page.', true);
      else await nbook[done ? 'tick' : 'untick'](openId, n, text);
      await askForKey();
    } catch (e) {
      // The page is drawn again below, with the item as it is now.
      if (e.changed) say('That item changed; try again.', true);
      else fail(e);
    }
    if (!editing) await drawPage().catch(() => {});
  }

  async function setTags() {
    const p = await nbook.read(openId);
    const typed = await ask({ heading: 'Tags', text: 'Separated by commas.', tip: 'A tag shows its pages from every shelf.', field: 'Tags', value: (p.tags || []).join(', '), yes: 'Save', empty: true, max: 300 });
    if (typed === null) return;
    await settle();
    await nbook.edit(openId, { tags: tagsOf(typed) });
    await drawPage();
    await askForKey();
  }

  /// Every shelf as a line to pick, nested; `but` and the shelves inside it left out.
  function shelfChoices(but = null, here = undefined) {
    const out = [{ value: 'top', label: 'No shelf', depth: 0, current: here === null }];
    const walk = (parent, depth) => {
      for (const s of nbook.shelves().filter((x) => placeOf(x.parent) === parent)) {
        if (s.id === but) continue;
        out.push({ value: s.id, label: s.name || 'Untitled', depth, current: here === s.id });
        walk(s.id, depth + 1);
      }
    };
    walk(null, 1);
    return out;
  }

  function pick(heading, options) {
    pickBox.querySelector('h2').textContent = heading;
    const box = pickBox.querySelector('.nb-pick-list');
    box.replaceChildren(...options.map((o) => {
      const b = document.createElement('button');
      b.type = 'button';
      b.className = `nb-pick-item nb-d${Math.min(o.depth || 0, 4)}`;
      b.dataset.pick = o.value;
      b.textContent = o.label;
      if (o.current) b.setAttribute('aria-current', 'true');
      return b;
    }));
    pickBox.showModal();
    return new Promise((resolve) => {
      let answer = null;
      box.onclick = (e) => { const b = e.target.closest('[data-pick]'); if (!b) return; answer = b.dataset.pick; pickBox.close(); };
      pickBox.querySelector('[data-close]').onclick = () => pickBox.close();
      pickBox.onclose = () => resolve(answer);
    });
  }

  async function movePage() {
    const e = nbook.index.pages[openId];
    const to = await pick('Move to…', shelfChoices(null, placeOf(e.shelf)));
    if (to === null) return;
    await nbook.move(openId, to === 'top' ? null : to);
    await drawPage();
  }

  async function toggleVersions(b) {
    const box = $('.nb-versions');
    const open = box.hidden;
    box.hidden = !open;
    b.setAttribute('aria-expanded', String(open));
    if (!open) return;
    box.innerHTML = '<p class="none">Asking the den…</p>';
    try {
      await settle();
      // Only whole numbers from the den's answer reach the page.
      const vs = (await nbook.versions(openId)).map((v) => ({ ...v, version: Number(v.version) })).filter((v) => Number.isInteger(v.version) && v.version > 0).sort((x, y) => y.version - x.version);
      box.innerHTML = `<h3>Versions</h3>${vs.length
        ? `<ol>${vs.map((v) => `<li><span>${esc(when(v.at))} · ${esc(size(v.size))}</span><button type="button" class="mini ghost" data-show-version="${v.version}">Show</button><button type="button" class="mini" data-restore-version="${v.version}">Restore this version</button></li>`).join('')}</ol>`
        : '<p class="none">The den has no version of this page yet.</p>'}`;
      drawLock();
    } catch (e) { box.innerHTML = `<p class="none">${esc(e.message)}</p>`; }
  }

  async function showVersion(b) {
    const li = b.closest('li');
    let view = li.querySelector('.nb-preview');
    if (view) { view.remove(); return; }
    view = document.createElement('div');
    view.className = 'nb-preview';
    li.append(view);
    try { drawBody(view, (await nbook.readVersion(openId, Number(b.dataset.showVersion))).text || ''); } catch (e) { view.textContent = e.message; }
  }

  async function restoreVersion(n) {
    await settle();
    await nbook.restoreVersion(openId, n);
    editing = false;
    await drawPage();
    nbook.flush().catch(() => {});
    say('Restored. The text before it is kept as a version too.');
    await askForKey();
  }

  async function binPage() {
    await settle();
    const id = openId;
    back();
    await nbook.bin(id);
    say('Moved to the Bin.');
  }

  // ---- Shelves ----------------------------------------------------------------

  async function newPage(shelf = null) {
    const title = await ask({ heading: 'New page', field: 'Title', yes: 'Make page', max: 300 });
    if (title === null) return;
    const id = await nbook.newPage({ title, shelf });
    binView = false;
    query = '';
    $('#nb-search').value = '';
    await openPage(id, true);
    await askForKey();
  }

  async function newShelf(parent = null) {
    const name = await ask({ heading: 'New shelf', field: 'Name', yes: 'Make shelf', max: 120 });
    if (name === null) return;
    if (parent !== null) folded.delete(parent);
    await nbook.newShelf(name, parent);
    await askForKey();
  }

  async function shelfActs(id) {
    const s = nbook.index.shelves[id];
    if (!s) return;
    const what = await pick(s.name || 'Shelf', [
      { value: 'page', label: 'New page here' }, { value: 'shelf', label: 'New shelf inside' },
      { value: 'rename', label: 'Rename' }, { value: 'move', label: 'Move to…' }, { value: 'remove', label: 'Remove shelf' },
    ]);
    if (what === 'page') await newPage(id);
    if (what === 'shelf') await newShelf(id);
    if (what === 'rename') {
      const name = await ask({ heading: 'Rename shelf', field: 'Name', value: s.name, yes: 'Save', max: 120 });
      if (name !== null) await nbook.renameShelf(id, name);
    }
    if (what === 'move') {
      const to = await pick('Move to…', shelfChoices(id, placeOf(s.parent)));
      if (to !== null) await nbook.moveShelf(id, to === 'top' ? null : to);
    }
    if (what === 'remove' && await ask({ heading: `Remove “${s.name}”?`, text: 'Its pages and shelves move up a level. No page is deleted.', yes: 'Remove' })) await nbook.removeShelf(id);
  }

  // Dragging on a desktop: a page or shelf onto a shelf goes into it; onto
  // the top third of a shelf, or onto a page, goes before it; onto empty
  // space, to the top level.
  let drag = null;
  const dropTarget = (e) => {
    const row = e.target.closest('.nb-shelf-row, .nb-tree [data-page]');
    if (!row) return { kind: 'top', node: tree };
    if (row.classList.contains('nb-shelf-row')) {
      const r = row.getBoundingClientRect();
      return { kind: 'shelf', id: row.parentElement.dataset.shelf, before: e.clientY - r.top < r.height * 0.3, node: row };
    }
    return { kind: 'page', id: row.dataset.page, node: row };
  };
  const unmark = () => tree.querySelectorAll('.nb-over').forEach((x) => x.classList.remove('nb-over'));
  tree.addEventListener('dragstart', (e) => {
    const p = e.target.closest?.('[data-page]');
    const s = e.target.closest?.('.nb-shelf-row');
    drag = p ? { kind: 'page', id: p.dataset.page } : s ? { kind: 'shelf', id: s.parentElement.dataset.shelf } : null;
    if (!drag) return;
    e.dataTransfer.effectAllowed = 'move';
    e.dataTransfer.setData('text/plain', drag.id);
  });
  tree.addEventListener('dragover', (e) => {
    if (!drag) return;
    e.preventDefault();
    unmark();
    dropTarget(e).node.classList.add('nb-over');
  });
  tree.addEventListener('dragend', () => { drag = null; unmark(); });
  tree.addEventListener('drop', async (e) => {
    if (!drag) return;
    e.preventDefault();
    unmark();
    const d = drag;
    drag = null;
    const t = dropTarget(e);
    try {
      if (t.kind === 'shelf' && t.id === d.id) return;
      if (t.kind === 'page' && t.id === d.id) return;
      const ts = t.kind === 'shelf' ? nbook.index.shelves[t.id] : null;
      const tp = t.kind === 'page' ? nbook.index.pages[t.id] : null;
      if (d.kind === 'page') {
        if (t.kind === 'top') await nbook.move(d.id, null);
        else if (tp) await nbook.move(d.id, placeOf(tp.shelf), tp.order - 0.5);
        else if (t.before) await nbook.move(d.id, placeOf(ts.parent));
        else await nbook.move(d.id, t.id);
      } else if (t.kind === 'top') await nbook.moveShelf(d.id, null);
      else if (tp) await nbook.moveShelf(d.id, placeOf(tp.shelf));
      else if (t.before) await nbook.moveShelf(d.id, placeOf(ts.parent), ts.order - 0.5);
      else await nbook.moveShelf(d.id, t.id);
    } catch (err) { fail(err); }
  });

  tree.addEventListener('change', (e) => {
    const box = e.target.closest?.('.nb-backlog input[data-item]');
    if (box) tickItem(box);
  });

  tree.addEventListener('click', async (e) => {
    try {
      const r = e.target.closest('[data-restore]');
      if (r) {
        await nbook.restore(r.dataset.restore);
        binView = false;
        await openPage(r.dataset.restore);
        return;
      }
      const acts = e.target.closest('[data-shelf-acts]');
      if (acts) return void await shelfActs(acts.dataset.shelfActs);
      const fold = e.target.closest('.nb-shelf-row');
      if (fold) {
        const id = fold.parentElement.dataset.shelf;
        folded.has(id) ? folded.delete(id) : folded.add(id);
        return drawList();
      }
      const p = e.target.closest('[data-page]');
      if (p && !p.closest('.nb-binned')) await openPage(p.dataset.page);
    } catch (err) { fail(err); }
  });

  // ---- The list's own buttons ---------------------------------------------------

  list.addEventListener('click', async (e) => {
    const b = e.target.closest('[data-nb], [data-tag], [data-book]');
    if (!b) return;
    try {
      if (b.dataset.tag !== undefined) { tag = tag === b.dataset.tag ? null : b.dataset.tag; return drawList(); }
      if (b.dataset.book !== undefined) return void await showBook(b.dataset.book);
      const what = b.dataset.nb;
      if (what === 'new-page') await newPage();
      if (what === 'new-shelf') await newShelf();
      if (what === 'recover') await recover();
      if (what === 'bin') { binView = !binView; backlogView = false; drawList(); }
      if (what === 'backlog') { backlogView = !backlogView; binView = false; query = ''; $('#nb-search').value = ''; ticked.clear(); drawList(); }
      if (what === 'export') await exportZip();
      if (what === 'key') await recoveryKey();
      if (what === 'folder') await keepFolder();
    } catch (err) { fail(err); }
  });
  $('#nb-search').addEventListener('input', () => { query = $('#nb-search').value.trim(); binView = false; backlogView = false; drawList(); });
  $('#nb-search').addEventListener('keydown', (e) => { if (e.key === 'Escape') { $('#nb-search').value = ''; query = ''; drawList(); } });

  page.addEventListener('click', async (e) => {
    const b = e.target.closest('[data-nb], [data-show-version], [data-restore-version]');
    if (!b) return;
    try {
      if (b.dataset.showVersion) return void await showVersion(b);
      if (b.dataset.restoreVersion) return void await restoreVersion(Number(b.dataset.restoreVersion));
      const what = b.dataset.nb;
      if (what === 'back') back();
      if (what === 'edit') { if (editing) await done(); else { editing = true; await drawPage(); $('.nb-text')?.focus(); } }
      if (what === 'tags') await setTags();
      if (what === 'move') await movePage();
      if (what === 'versions') await toggleVersions(b);
      if (what === 'bin-page') await binPage();
    } catch (err) { fail(err); }
  });
  page.addEventListener('input', (e) => {
    if (!openId || !editing) return;
    if (e.target.classList.contains('nb-text') || e.target.classList.contains('nb-title-in')) queueSave();
  });
  page.addEventListener('change', (e) => {
    const n = e.target.closest?.('.nb-body input[type="checkbox"][data-n]');
    if (n) tick(Number(n.dataset.n), n.dataset.text ?? '', n.checked);
  });

  // ---- The recovery key ------------------------------------------------------

  async function recoveryKey() {
    const has = !!own.nbKey;
    keyBox.querySelector('.nb-key-none').hidden = has;
    keyBox.querySelector('.nb-key-acts').hidden = !has;
    keyBox.querySelector('[data-nb="save-passkey"]').hidden = !passkeys();
    keyBox.querySelector('.nb-code-field').hidden = true;
    keyBox.querySelector('.nb-code').value = '';
    keyBox.querySelector('.nb-key-out').textContent = '';
    keyBox.querySelector('[data-nb="recover-other"]').disabled = own.readOnly;
    if (!keyBox.open) keyBox.showModal();
  }
  keyBox.addEventListener('click', async (e) => {
    const b = e.target.closest('[data-nb], [data-close]');
    if (!b) return;
    const out = keyBox.querySelector('.nb-key-out');
    if (b.dataset.close !== undefined) return keyBox.close();
    try {
      if (b.dataset.nb === 'show-code') {
        const input = keyBox.querySelector('.nb-code');
        input.value = await recoveryCode(own.nbKey);
        keyBox.querySelector('.nb-code-field').hidden = false;
        input.focus();
        input.select();
        await den.kv.put('nb:keyed', 'code');
      }
      if (b.dataset.nb === 'save-passkey') {
        await saveNotebookKey(own.nbKey, location.host);
        out.textContent = 'Saved to a passkey.';
        await den.kv.put('nb:keyed', 'passkey');
      }
      if (b.dataset.nb === 'recover-other') { keyBox.close(); await recover(); }
    } catch (err) { out.textContent = err.message; }
  });
  bubbles(keyBox);

  async function recover() {
    const code = await ask({
      heading: 'Open with a recovery key', text: 'Pages on this device move into that notebook.', tip: 'The code you saved: 11 groups of 5.', field: 'Code', yes: 'Open', max: 120,
      more: passkeys() ? { text: 'Saved it to a passkey?', button: 'Use a passkey', run: () => { document.getElementById('ask')?.close(); fromPasskey(); } } : null,
    });
    if (!code) return;
    say('Opening…');
    try {
      await own.recover(code);
      await den.kv.put('nb:keyed', 'code');
      say('Opened.');
      drawList();
      warm();
    } catch (e) { fail(e); }
  }

  async function fromPasskey() {
    try {
      const key = await notebookKeyFromPasskey();
      say('Opening…');
      await own.recover(await recoveryCode(key));
      await den.kv.put('nb:keyed', 'passkey');
      say('Opened.');
      drawList();
      warm();
    } catch (e) { fail(e); }
  }

  // ---- The folder, and the export ------------------------------------------------

  /// Every page this notebook lists, as kept here or fetched; one the den does not have yet keeps its title only.
  async function allPages(binned = false, nb = nbook) {
    const out = new Map();
    for (const p of [...nb.pages(), ...(binned ? nb.pages({ binned: true }) : [])]) {
      try { out.set(p.id, await nb.read(p.id)); } catch { /* its title, from the index */ }
    }
    return out;
  }
  /// Fetched once the notebook opens, so search finds words in every page.
  const warm = () => allPages().then(() => { if (shown && query) drawList(); }, () => {});

  function fileName(nb) {
    const name = [denName() || 'den', ...(nb === own ? [] : [agentName(nb.agent)])].join(' ').normalize('NFKC').replace(/[^\p{L}\p{N}]+/gu, '-').replace(/^-+|-+$/g, '').toLowerCase().slice(0, 60) || 'den';
    return `notebook-${name}-${day()}.zip`;
  }

  /// A top-level folder name no folder in files takes yet: name, or "name (2)"…
  function freeTop(files, name) {
    const tops = new Set([...files.keys()].filter((f) => f.includes('/')).map((f) => f.split('/')[0].toLowerCase()));
    let out = name;
    for (let n = 2; tops.has(out.toLowerCase()); n++) out = `${name} (${n})`;
    return out;
  }

  /// A notebook's files as the export writes them.
  async function filesOf(nb) {
    const pages = await allPages(true, nb);
    const files = layout(nb.index, pages);
    // The Bin too (layout leaves it out): its pages, as if on no shelf, in a
    // top-level "Bin" folder (one no shelf already takes).
    const binned = nb.pages({ binned: true });
    if (binned.length) {
      const bin = freeTop(files, 'Bin');
      const index = { shelves: {}, pages: Object.fromEntries(binned.map(({ id, ...e }) => [id, { ...e, shelf: null, binned: null }])) };
      for (const [path, text] of layout(index, pages)) files.set(`${bin}/${path}`, text);
    }
    return files;
  }

  /// The notebook in front, or (from den-ui's dialogs) the person's own, with
  /// each of their agents' notebooks opened here in an "Agents" folder, one
  /// folder each by the agent's name.
  async function exportZip(nb = nbook, all = false) {
    if (!nb.nbKey) return say('This device has no notebook yet.');
    await settle();
    const files = await filesOf(nb);
    const agents = all ? [...agentBooks.values()].filter((b) => b.nbKey) : [];
    const top = agents.length ? freeTop(files, 'Agents') : '';
    // Each by its name as a safe folder name (the agent chose it), once; none left: its device's.
    const taken = new Set();
    for (const b of agents) {
      const name = unique(taken, clean(agentName(b.agent), `m-${b.agent.slice(0, 20)}`), '');
      for (const [path, text] of await filesOf(b)) files.set(`${top}/${name}/${path}`, text);
    }
    const bytes = zip(files);
    const url = URL.createObjectURL(new Blob([bytes], { type: 'application/zip' }));
    Object.assign(document.createElement('a'), { href: url, download: fileName(nb) }).click();
    setTimeout(() => URL.revokeObjectURL(url), 60_000);
  }

  const folder = typeof globalThis.showDirectoryPicker === 'function' ? new LiveFolder(den.kv) : null;
  let folderState = 'none';
  let folderRun = Promise.resolve();
  let folderTimer;
  async function drawFolder() {
    if (!folder) return;
    folderState = await folder.state().catch(() => 'none');
    // The folder is the person's own notebook's only.
    const b = $('[data-nb="folder"]');
    b.hidden = nbook !== own;
    b.disabled = own.readOnly;
    b.textContent = folderState === 'reconnect' ? 'Reconnect folder' : 'Keep a folder';
    $('.nb-folder').hidden = folderState !== 'ok' || nbook !== own;
  }
  /// One write at a time, of the notebook as it is when the write starts.
  function writeFolder() {
    if (!folder || !own.nbKey) return;
    folderRun = folderRun.then(async () => {
      if (await folder.state() !== 'ok') return;
      await folder.write(layout(own.index, await allPages(false, own)));
    }).catch((e) => say(`The folder was not updated: ${e.message}`, true));
  }
  async function keepFolder() {
    try {
      if (folderState === 'reconnect') { if (!await folder.resume()) return; } else await folder.connect();
    } catch (e) {
      if (e?.name !== 'AbortError') fail(e);
      return;
    }
    await drawFolder();
    writeFolder();
  }

  // ---- Events from den.notebook, and from the agents' notebooks opened here ----------------

  let drawTimer;
  let booksTimer;
  async function on(d) {
    const from = d.nb || own.prefix;
    // Own's changes: the folder follows them.
    if (from === own.prefix && (d.what === 'changed' || d.what === 'conflict')) {
      clearTimeout(folderTimer);
      folderTimer = setTimeout(writeFolder, 400);
    }
    if (from !== nbook.prefix) {
      // A notebook not in front: what waits there is said once it is; own's
      // changes may list or drop an agent in the switcher.
      const k = kept.get(from) || {};
      const book = from === own.prefix ? own : [...agentBooks.values()].find((b) => b.prefix === from);
      if (d.what === 'large') Object.assign(k, { trouble: 'large', troubleId: d.id });
      if (d.what === 'quota' || d.what === 'full' || d.what === 'unsent') k.trouble = d.what;
      if (d.what === 'changed' && !book?.unsent()) Object.assign(k, { trouble: null, troubleId: null });
      kept.set(from, k);
      if (from === own.prefix && shown) { clearTimeout(booksTimer); booksTimer = setTimeout(drawBooks, 50); }
      return;
    }
    if (d.what === 'large') {
      // Said once in the open too: it waits until the page is shorter.
      const fresh = trouble !== 'large' || troubleId !== d.id;
      trouble = 'large';
      troubleId = d.id;
      if (fresh) say(why(), true);
    }
    if (d.what === 'quota' || d.what === 'full' || d.what === 'unsent') trouble = d.what;
    if (d.what === 'changed' && !nbook.unsent()) { trouble = null; troubleId = null; }
    if (d.what === 'lock') {
      // This tab holds the notebook now: what the other tab kept, read again.
      lastStatus = null;
      if (shown) { drawList(); drawPage(); nbook.sync().catch(() => {}); }
    }
    drawStatus();
    if (d.what === 'conflict') {
      say('Another device changed this page first. Your text is kept beside it as a copy “(copy from this device)”.');
      // Out of the editor, the page in front is drawn again below.
      if (d.page && d.page === openId && !editing && !nbook.index.pages[openId]) openId = d.id;
    }
    // In the editor, the page's new text shows, or the editor's unsaved words
    // go beside it: never over it (followEditor, saveOne).
    if (d.what === 'changed' || d.what === 'conflict') followEditor(d).catch(fail);
    if (!shown) return;
    clearTimeout(drawTimer);
    drawTimer = setTimeout(() => { drawList(); if (!editing) drawPage(true); }, 50);
  }

  phone.addEventListener('change', () => { if (shown) drawList(); });

  return {
    on,
    exportZip: () => exportZip(own, true),
    /// The agents' notebooks opened on this page, every listed one opened first
    /// (den-ui's Forget and Delete account flush them and say what is unsent).
    agentBooks: () => [...agentBooks.values()],
    openAgents: () => Promise.all(own.agents().map((a) => agentBook(a.key).catch(() => null))),
    recoveryKey,
    async open() {
      shown = true;
      // Read-only (another tab holds it): the notebook as that tab last kept it.
      // Own's too, when an agent's is in front: it lists the agents.
      const books = new Set([own, nbook]);
      for (const nb of books) if (nb.readOnly) await nb.reload().catch(() => {});
      drawList();
      drawPage();
      drawFolder();
      for (const nb of books) {
        if (!nb.nbKey) continue;
        nb.sync().catch(() => {});
        nb.purge().catch(() => {});
      }
      if (nbook.nbKey) warm();
    },
    /// Out of sight: the editor's last words kept, the page read again next time.
    async close() {
      shown = false;
      await settle();
      if (editing) { editing = false; nbook.flush().catch(() => {}); }
    },
  };
}
