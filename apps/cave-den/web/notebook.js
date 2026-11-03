// The notebook on this device. Every change is kept here first (kv, under the
// notebook's prefix: key, index, page:<id>, ver, outbox) and only then sealed
// and sent to the den, which sees ids, sizes, versions and times, never words.
// Nothing written is dropped: a refused write stays in the outbox, and a page
// another device changed first keeps both texts. Each page says who last
// changed its words (by: that device's key); a box ticked does not count, and
// a copy keeps the writer of the words it holds. `by` is what a holder of the
// key says, not signed: under a new key only the agent's own pages keep it.
import { newKey, indexOf, newPageRef, seal, open, fromRecoveryCode, emptyIndex, mergeIndex } from './notebook-core.js';
import { checks, toggleCheck } from './notebook-md.js';

const DAY = 86_400_000;
const BIN_DAYS = 30;
const INDEX_TRIES = 5;
const OLD_TRIES = 5; // deletes of an old index refused because it changed, before the next flush tries again
const NO_NOTEBOOK = 'No notebook on this den opens with that key.';
const NO_DEN = 'The den cannot be reached now; try again once you are in.';
const COPY = '(copy from this device)';
const OTHER_COPY = '(copy from another device)';
const ELSEWHERE = 'The notebook is open in another tab.';
const NO_VERSION = 'The den sent a page without its version number.';
const CHANGED = 'That item changed; list the backlog again.';

const b64 = (u8) => { let s = ''; for (const x of u8) s += String.fromCharCode(x); return btoa(s); };
const unb64 = (s) => Uint8Array.from(atob(s), (c) => c.charCodeAt(0));
const clone = (x) => JSON.parse(JSON.stringify(x));
const same = (a, b) => a.length === b.length && a.every((x, i) => x === b[i]);
const DEVICE = /^[0-9a-f]{64}$/;
/// A page's writer as read out: a device key, or none.
const writer = (by) => (typeof by === 'string' && DEVICE.test(by) ? by : null);
// A page's text with every box unticked: a tick changes no words.
const unticked = (text) => checks(String(text ?? '')).reduce((t, c) => (c.done ? toggleCheck(t, c.n) : t), String(text ?? ''));
// The same words, ticks aside: title, text and tags.
const sameWords = (a, b) => a.title === b.title && JSON.stringify(a.tags) === JSON.stringify(b.tags) && unticked(a.text) === unticked(b.text);
const byOrder = (a, b) => (a.order - b.order) || (a.at - b.at) || (a.id < b.id ? -1 : 1);
/// A time for an entry that is later than its last one, so the newest change wins a merge.
const stamp = (e) => Math.max(Date.now(), (e?.at ?? 0) + 1);
const offline = (e) => Object.assign(new Error(NO_DEN), { offline: true, cause: e });
/// A refusal of the den's size limit, found before anything is sent.
const TOO_LARGE = { ok: false, status: 413 };
/// A notebook key as base64: 32 bytes, or not one.
const keyBytes = (s) => { try { return unb64(s).length === 32; } catch { return false; } };

export class Notebook {
  /// client: the DenClient (kv, base, sessionToken, on, me). flushMs: how
  /// long after the last change the den copy goes up; 0 leaves it to flush().
  /// prefix: where in kv this notebook is kept; the person's own is 'nb:',
  /// an agent's opened on its owner's device 'nba:<agent device key>:'.
  /// key: that notebook's key (base64), kept under the prefix by load() when
  /// none is kept there yet; one already kept is the one used.
  constructor(client, { fetch = globalThis.fetch, flushMs = 2000, prefix = 'nb:', key = null } = {}) {
    this.client = client;
    this.prefix = prefix;
    this.given = key;
    this.http = (url, init) => fetch(url, init);
    this.flushMs = flushMs;
    this.queue = Promise.resolve();
    this.readOnly = false; // another tab of this browser holds the notebook
    this.moved = new Map(); // a page's id before a new key → its id now
    this.writes = 0; // changes on their way (a new key waits for them)
    this.rotating = null; // a new key being made (changes wait for it)
    this.unfinished = false; // a new key whose making failed part way: memory is read again from kv first
    this.clear();
  }

  clear() {
    clearTimeout(this.timer);
    this.nbKey = null;
    this.ix = null; // the index's own { id, key, write }
    this.index = emptyIndex();
    this.texts = new Map(); // page id → Page, as kept in kv
    this.ver = {}; // item id → the den's version this device last saw
    this.outbox = new Set(); // ids changed here and not yet on the den
    this.gen = new Map(); // id → how many changes this session, so a send never clears a newer one
    this.former = []; // { id, write } of indexes this device left: deleted only by deleteAll
    this.pending = false; // a notebook key linked in while another tab held the notebook (pending-key)
    this.removing = []; // agents removed in a tab that did not hold the notebook (remove-agents)
    this.rotateDue = false; // a new key asked for and not yet made (rotate)
    this.rotated = false; // items of the key before still on the den (rotated-from)
    this.vanished = false; // an agent's notebook the den no longer has: nothing goes up from here
    this.wrote = new Set(); // ids of the pages whose words this device wrote (mine)
    this.wroteChanged = false;
    this.wroteAdded = new Set(); // ids added to mine and not yet saved
    this.wroteLeft = false; // an id left mine and that is not yet saved
  }

  get kv() { return this.client.kv; }

  /// This notebook's kv key for name.
  slot(name) { return this.prefix + name; }

  /// A page as this device writes it: by is this device's key. A copy of
  /// words already written keeps their writer instead (by: a key or null).
  written(page, by = this.client.me?.key || undefined) {
    const { by: _, ...rest } = page;
    return by === undefined ? rest : { ...rest, by };
  }

  /// Whether this device wrote the words page id holds here (mine). Kept
  /// here, never sent: `by` is a claim anyone with the key can make.
  /// An id leaving is saved before the page's new words (dropWrote), one
  /// joining after them (saveWrote): a stop between never leaves words this
  /// device did not write marked as its.
  own(id, yes) {
    if (this.wrote.has(id) === !!yes) return;
    if (yes) {
      this.wrote.add(id);
      this.wroteAdded.add(id);
    } else {
      this.wrote.delete(id);
      this.wroteAdded.delete(id);
      this.wroteLeft = true;
    }
    this.wroteChanged = true;
  }

  /// Before the pages are written: mine without the ids that left it (and
  /// without those joining it, not kept yet).
  async dropWrote() {
    if (!this.wroteLeft || this.readOnly) return;
    this.wroteLeft = false;
    await this.kv.put(this.slot('mine'), [...this.wrote].filter((id) => !this.wroteAdded.has(id)));
  }

  /// After the pages are written: mine as it is.
  async saveWrote() {
    if (!this.wroteChanged || this.readOnly) return;
    this.wroteChanged = false;
    this.wroteLeft = false;
    this.wroteAdded.clear();
    await this.kv.put(this.slot('mine'), [...this.wrote]);
  }

  /// A page's writer as this device knows it: one naming this device whose
  /// words this device did not write (someone with the key claims it) is none.
  claimed(id, page) {
    const by = writer(page?.by);
    return by && by === this.client.me?.key && !this.wrote.has(id) ? null : by;
  }

  /// An agent's notebook says which it is (nb: its prefix), so the screen
  /// tells its events from the person's own.
  emit(what, id, more) { this.client.on('notebook', { what, ...(id ? { id } : {}), ...more, ...(this.prefix !== 'nb:' ? { nb: this.prefix } : {}) }); }

  /// One flush, sync, purge or deleteAll at a time.
  serial(f) {
    const run = this.queue.then(f, f);
    this.queue = run.catch(() => {});
    return run;
  }

  /// In a browser, one tab at a time keeps and sends this device's notebook:
  /// it holds the Web Lock `name` for its life (an agent's notebook opened
  /// here: `name:<its prefix>`, one lock each). A tab that cannot have it is
  /// read-only (no writes, no flush) until the other tab closes; then it takes
  /// the lock, reads the notebook again from kv and carries on. Without Web
  /// Locks (an agent) nothing changes.
  hold(name, locks = globalThis.navigator?.locks) {
    if (!name || !locks?.request) return Promise.resolve();
    if (this.prefix !== 'nb:') name = `${name}:${this.prefix}`;
    const forever = () => new Promise(() => {});
    return new Promise((resolve) => {
      const ask = (opts, f) => { try { return locks.request(name, opts, f); } catch { return Promise.reject(); } };
      ask({ ifAvailable: true }, (lock) => {
        if (lock) { resolve(); return forever(); }
        this.readOnly = true;
        resolve();
        ask({}, async () => {
          // In the queue, so a dialog's reload (below) never runs inside it.
          await this.serial(async () => { await this.load({ holding: true }); this.readOnly = false; });
          this.emit('lock');
          this.emit('changed');
          if (this.outbox.size) this.schedule();
          await this.takePending().catch(() => {});
          return forever();
        }).catch(() => {});
        return undefined;
      }).catch(() => resolve());
    });
  }

  /// Throws in a tab that does not hold the notebook (hold).
  mine() {
    if (this.readOnly) throw Object.assign(new Error(ELSEWHERE), { elsewhere: true });
  }

  // ---- Kept on this device ------------------------------------------------

  /// holding: this tab holds the notebook (or is taking it), so it may finish
  /// what kv says is unfinished.
  async load({ holding = !this.readOnly } = {}) {
    this.clear();
    // A new key that was being made when the page or agent stopped: finished.
    const rotating = holding && await this.kv.get(this.slot('rotating'));
    if (rotating) await this.finishRotation(rotating);
    // An agent's notebook whose key in the owner's index is not the one kept
    // here (the agent has a new key): the one given wins, and what was not
    // sent under the old one comes along as pages.
    if (this.given && holding && this.prefix.startsWith('nba:')) await this.switchKey(this.given);
    this.pending = !!(await this.kv.get(this.slot('pending-key')));
    this.removing = (await this.kv.get(this.slot('remove-agents'))) || [];
    this.rotateDue = !!(await this.kv.get(this.slot('rotate')));
    this.rotated = !!(await this.kv.get(this.slot('rotated-from')))?.length;
    this.vanished = !!(await this.kv.get(this.slot('vanished')));
    this.wrote = new Set((await this.kv.get(this.slot('mine'))) || []);
    let k = await this.kv.get(this.slot('key'));
    if (!k && this.given) {
      k = this.given;
      // Kept only by the tab that holds the notebook: one kept by another tab
      // would make the holding tab's switchKey take old pages for the new key's.
      if (holding) await this.kv.put(this.slot('key'), k);
    }
    if (!k) return false;
    this.nbKey = unb64(k);
    this.ix = await indexOf(this.nbKey);
    this.index = mergeIndex(emptyIndex(), (await this.kv.get(this.slot('index'))) || emptyIndex());
    this.ver = (await this.kv.get(this.slot('ver'))) || {};
    this.outbox = new Set((await this.kv.get(this.slot('outbox'))) || []);
    this.former = (await this.kv.get(this.slot('former'))) || [];
    for (const id of Object.keys(this.index.pages)) {
      const p = await this.kv.get(this.slot(`page:${id}`));
      if (p) this.texts.set(id, p);
    }
    if (holding) await this.takeCarried();
    return true;
  }

  /// Pages carried over from a key this device no longer uses (carry), added
  /// as pages of this notebook under the ids the record gives them, so a
  /// second try adds none twice; the record goes once they are kept.
  async takeCarried() {
    const carry = (await this.kv.get(this.slot('carry'))) || [];
    if (!carry.length) return;
    const ids = [];
    for (const c of carry) {
      if (this.index.pages[c.ref.id]) continue;
      const p = c.page;
      // Its words are whoever's last changed them (this device's, when it did): a tick here does not make them this device's.
      const own = c.mine === true && writer(p.by) === this.client.me?.key;
      const by = writer(p.by) === this.client.me?.key && !own ? null : writer(p.by);
      ids.push(this.addPage({ title: [p.title, COPY].filter(Boolean).join(' '), text: typeof p.text === 'string' ? p.text : '', shelf: null, tags: Array.isArray(p.tags) ? p.tags.filter((t) => typeof t === 'string') : [], ref: c.ref, by, own }));
    }
    await this.persist(ids, true);
    await this.kv.del(this.slot('carry'));
  }

  /// Another key kept under this prefix than the one given: this prefix's
  /// state goes. The pages not yet sent are kept first, in one record (carry)
  /// that load takes once the given key is kept (takeCarried). The index goes
  /// last before the key: a stop before it comes back here and finishes.
  async switchKey(given) {
    const kv = this.kv;
    const kept = await kv.get(this.slot('key'));
    if (kept === given) return;
    // No key kept but pages are (addAgent and removeAgent let the key go):
    // they are a key's before, so they go the same way.
    if (!kept && !(await kv.get(this.slot('index')))) return;
    const index = (await kv.get(this.slot('index'))) || emptyIndex();
    const outbox = (await kv.get(this.slot('outbox'))) || [];
    const carry = (await kv.get(this.slot('carry'))) || [];
    const wrote = new Set((await kv.get(this.slot('mine'))) || []);
    for (const id of outbox) {
      const page = index.pages?.[id] && !carry.some((c) => c.from === id) && await kv.get(this.slot(`page:${id}`));
      if (page) carry.push({ from: id, ref: newPageRef(), page, mine: wrote.has(id) });
    }
    if (carry.length) await kv.put(this.slot('carry'), carry);
    for (const id of Object.keys(index.pages || {})) await kv.del(this.slot(`page:${id}`));
    for (const name of ['ver', 'outbox', 'former', 'keyed', 'pending-key', 'remove-agents', 'rotate', 'rotated-from', 'vanished', 'mine', 'conflicts', 'index']) await kv.del(this.slot(name));
    await kv.put(this.slot('key'), given);
  }

  /// Read again from kv, in a tab that does not hold the notebook; one at a
  /// time with the lock handover, which reads it in the same queue.
  reload() {
    return this.serial(async () => { if (this.readOnly) await this.load(); });
  }

  mark(id) {
    this.outbox.add(id);
    this.gen.set(id, (this.gen.get(id) || 0) + 1);
  }

  /// Sent: off the outbox, unless it changed again while on its way.
  sent(id, gen) {
    if (this.gen.get(id) === gen) this.outbox.delete(id);
  }

  /// The outbox first, then what it names: a crash between them sends an older copy, never nothing.
  async persist(pages = [], index = false) {
    await this.kv.put(this.slot('outbox'), [...this.outbox]);
    // Ids leaving mine before the pages, ids joining it after: a stop between
    // leaves a page this device wrote not marked so (it reads as no one's),
    // never words it did not write marked as its.
    await this.dropWrote();
    for (const id of pages) await this.kv.put(this.slot(`page:${id}`), clone(this.texts.get(id)));
    await this.saveWrote();
    if (index) await this.kv.put(this.slot('index'), clone(this.index));
    this.emit('changed');
    this.schedule();
  }

  async saveState() {
    await this.kv.put(this.slot('ver'), { ...this.ver });
    await this.kv.put(this.slot('outbox'), [...this.outbox]);
  }

  schedule() {
    if (!this.flushMs) return;
    clearTimeout(this.timer);
    this.timer = setTimeout(() => this.flush().catch(() => {}), this.flushMs);
  }

  /// Hold nbKey, with index (at the den's version base) as its index. The
  /// index of a notebook left behind stays on the den (its recovery code
  /// still opens it) until Delete account.
  async take(nbKey, index, base, dirty) {
    const ix = await indexOf(nbKey);
    if (this.ix && this.ix.id !== ix.id) {
      if (!this.former.some((f) => f.id === this.ix.id)) this.former.push({ id: this.ix.id, write: this.ix.write });
      await this.kv.put(this.slot('former'), this.former);
      this.outbox.delete(this.ix.id);
      delete this.ver[this.ix.id];
      // A recovery key saved for the notebook left behind opens only that one:
      // the next write asks for one again (the screen keeps it once saved).
      await this.kv.del(this.slot('keyed'));
    }
    this.nbKey = nbKey;
    this.ix = ix;
    await this.absorb(index);
    this.ver[ix.id] = base;
    if (dirty) this.mark(ix.id);
    await this.saveState();
    await this.kv.put(this.slot('index'), clone(this.index));
    // The key last: once it is kept, everything it opens is kept too.
    await this.kv.put(this.slot('key'), b64(nbKey));
    this.emit('changed');
    this.schedule();
  }

  /// A key a linked device sent and still waiting, dropped: this tab took
  /// one itself (adopt, recover), and the waiting one is not taken later.
  async dropWaiting() {
    await this.kv.del(this.slot('pending-key'));
    this.pending = false;
  }

  /// Two first changes at once share one new key. A key a linked device sent
  /// while another tab held the notebook is taken instead of a new one.
  create() {
    if (this.nbKey) return Promise.resolve();
    this.mine();
    this.creating ??= (async () => {
      // In the queue: never inside an adopt or take on its way (create is never called from it).
      if (await this.serial(() => this.load())) return;
      const waiting = await this.kv.get(this.slot('pending-key'));
      if (!waiting) { await this.take(newKey(), emptyIndex(), 0, true); return; }
      try {
        await this.adopt(unb64(waiting));
      } catch (e) {
        // Taken, then the den failed: the page is made all the same and goes up later.
        if (!this.nbKey) throw e;
        this.emit('unsent');
      }
    })().finally(() => { this.creating = null; });
    return this.creating;
  }

  /// This device's notebook joins the one nbKey opens: its pages keep their
  /// own keys, so only the index changes. It waits for any flush on its way.
  /// In a tab that does not hold the notebook, the key waits in kv
  /// (pending-key) until this tab, or the one that holds it, takes it.
  adopt(nbKey) {
    return this.serial(async () => {
      if (this.readOnly) {
        await this.kv.put(this.slot('pending-key'), b64(nbKey));
        this.pending = true;
        this.emit('waiting');
        return;
      }
      // Never on memory a failed new key left behind: read again first, or refused.
      await this.settle();
      if (this.nbKey && same(this.nbKey, nbKey)) return;
      let got = null;
      try { got = await this.fetchIndex(await indexOf(nbKey)); } catch { /* offline: merged on the next flush */ }
      const mine = Object.keys(this.index.pages).length + Object.keys(this.index.shelves).length + Object.keys(this.index.agents).length > 0;
      await this.take(nbKey, got ? got.index : emptyIndex(), got ? got.version : 0, !got || mine);
      await this.dropWaiting();
      await this.syncNow();
    });
  }

  /// A notebook key that came by link while another tab held the notebook,
  /// taken now that this one does. It stays in kv until it is taken.
  async takePending() {
    if (this.readOnly) return;
    await this.takeRemovals();
    const k = await this.kv.get(this.slot('pending-key'));
    if (!k) return;
    await this.adopt(unb64(k));
    await this.dropWaiting();
    this.emit('changed');
  }

  /// Opens the notebook a recovery code names. It never makes one: a key with
  /// no index on the den is refused, and nothing is kept.
  recover(code) {
    return this.serial(async () => {
      this.mine();
      await this.settle();
      const nbKey = await fromRecoveryCode(code);
      const got = await this.fetchIndex(await indexOf(nbKey));
      if (!got) throw new Error(NO_NOTEBOOK);
      if (this.nbKey && same(this.nbKey, nbKey)) return;
      await this.take(nbKey, got.index, got.version, this.nbKey !== null);
      await this.dropWaiting();
      await this.syncNow();
    });
  }

  /// Merge another index into this one. A page purged elsewhere comes back
  /// when this device still had words to send, or took it out of the bin
  /// after it can have been binned (a purge takes only pages binned more than
  /// 30 days before it, so such a restore raced the purge): its text is kept
  /// here and goes up again as a new item. An entry merely older than the bin
  /// stays gone: the deletion is honoured.
  async absorb(remote) {
    const before = this.index;
    const merged = mergeIndex(before, remote);
    for (const [id, e] of Object.entries(before.pages)) {
      if (merged.pages[id] || !this.texts.has(id)) continue;
      const restored = !e.binned && e.at > (merged.gone[id] ?? 0) - BIN_DAYS * DAY;
      if (!this.outbox.has(id) && !restored) continue;
      merged.pages[id] = { ...e, binned: null, at: Math.max(Date.now(), (merged.gone[id] ?? 0) + 1) };
      this.ver[id] = 0;
      this.mark(id);
      if (this.ix) this.mark(this.ix.id);
    }
    this.index = merged;
    for (const id of [...this.texts.keys()]) {
      if (merged.pages[id]) continue;
      this.texts.delete(id);
      delete this.ver[id];
      await this.kv.del(this.slot(`page:${id}`));
    }
  }

  // ---- Reading the index --------------------------------------------------

  shelves() {
    return Object.entries(this.index.shelves).map(([id, s]) => ({ id, ...clone(s) })).sort(byOrder);
  }

  /// binned: false (the default) leaves binned pages out, true gives only them.
  pages({ shelf, tag, binned = false } = {}) {
    return Object.entries(this.index.pages).map(([id, p]) => ({ id, ...clone(p) }))
      .filter((p) => !!p.binned === binned
        && (shelf === undefined || p.shelf === shelf)
        && (tag === undefined || p.tags.includes(tag)))
      .sort(byOrder);
  }

  tags() {
    return [...new Set(this.pages().flatMap((p) => p.tags))].sort();
  }

  entry(id) {
    const e = this.index.pages[id];
    if (!e) throw new Error('That page is not in this notebook.');
    return e;
  }

  shelf(id) {
    const s = this.index.shelves[id];
    if (!s) throw new Error('That shelf is not in this notebook.');
    return s;
  }

  nextOrder(things, field, parent) {
    return Math.max(-1, ...Object.values(things).filter((x) => x[field] === parent).map((x) => x.order)) + 1;
  }

  // ---- Shelves --------------------------------------------------------------

  async changeIndex() {
    this.mine();
    this.mark(this.ix.id);
    await this.persist([], true);
  }

  async newShelf(name, parent = null) {
    this.mine();
    if (!this.nbKey) await this.create();
    if (parent !== null) this.shelf(parent);
    const id = newPageRef().id;
    this.index.shelves[id] = { name, parent, order: this.nextOrder(this.index.shelves, 'parent', parent), at: Date.now() };
    await this.changeIndex();
    return id;
  }

  async renameShelf(id, name) {
    this.mine();
    const s = this.shelf(id);
    Object.assign(s, { name, at: stamp(s) });
    await this.changeIndex();
  }

  async moveShelf(id, parent, order) {
    this.mine();
    const s = this.shelf(id);
    for (let p = parent; p !== null; p = this.shelf(p).parent) {
      if (p === id) throw new Error('A shelf cannot go inside itself.');
    }
    Object.assign(s, { parent, order: order ?? this.nextOrder(this.index.shelves, 'parent', parent), at: stamp(s) });
    await this.changeIndex();
  }

  /// Its pages and shelves move to its parent.
  async removeShelf(id) {
    this.mine();
    const s = this.shelf(id);
    for (const x of Object.values(this.index.shelves)) if (x.parent === id) Object.assign(x, { parent: s.parent, at: stamp(x) });
    for (const p of Object.values(this.index.pages)) if (p.shelf === id) Object.assign(p, { shelf: s.parent, at: stamp(p) });
    delete this.index.shelves[id];
    this.index.gone[id] = stamp(s);
    await this.changeIndex();
  }

  // ---- Pages --------------------------------------------------------------

  async newPage({ title = '', text = '', shelf = null, tags = [] } = {}) {
    this.mine();
    if (!this.nbKey) await this.create();
    const id = this.addPage({ title, text, shelf, tags });
    await this.persist([id], true);
    return id;
  }

  /// by: the writer of words copied from another page (a key, or null for
  /// none); left out, this device wrote them. own: this device wrote them
  /// (mine), when they were copied from a page it wrote.
  addPage({ title, text, shelf, tags, order, ref = newPageRef(), by, own = by === undefined }) {
    const at = Date.now();
    this.texts.set(ref.id, this.written({ v: 1, title, text, tags: [...tags], at }, by));
    this.own(ref.id, own);
    this.index.pages[ref.id] = {
      key: ref.key, write: ref.write, title, shelf, tags: [...tags],
      order: order ?? this.nextOrder(this.index.pages, 'shelf', shelf), at, binned: null,
    };
    this.mark(ref.id);
    this.mark(this.ix.id);
    return ref.id;
  }

  async edit(id, { title, text, tags } = {}) {
    this.mine();
    this.entry(id);
    await this.read(id);
    // Looked up after the read: a sync on its way may have replaced the entry.
    const e = this.entry(id);
    const page = this.texts.get(id);
    const next = this.written({ ...page, v: 1, at: stamp(page) });
    if (title !== undefined) next.title = title;
    if (text !== undefined) next.text = text;
    if (tags !== undefined) next.tags = [...tags];
    this.texts.set(id, next);
    this.own(id, true);
    this.mark(id);
    const listed = e.title !== next.title || JSON.stringify(e.tags) !== JSON.stringify(next.tags);
    if (listed) {
      Object.assign(e, { title: next.title, tags: [...next.tags], at: stamp(e) });
      this.mark(this.ix.id);
    }
    await this.persist([id], listed);
  }

  async move(id, shelf, order) {
    this.mine();
    const e = this.entry(id);
    if (shelf !== null) this.shelf(shelf);
    Object.assign(e, { shelf, order: order ?? this.nextOrder(this.index.pages, 'shelf', shelf), at: stamp(e) });
    await this.changeIndex();
  }

  async bin(id) {
    this.mine();
    const e = this.entry(id);
    Object.assign(e, { binned: Date.now(), at: stamp(e) });
    await this.changeIndex();
  }

  async restore(id) {
    this.mine();
    const e = this.entry(id);
    Object.assign(e, { binned: null, at: stamp(e) });
    if (e.shelf !== null && !this.index.shelves[e.shelf]) e.shelf = null;
    await this.changeIndex();
  }

  /// Deletes on the den what has been in the bin more than 30 days. One the den
  /// cannot be asked about now stays in the bin for the next purge.
  purge(now = Date.now()) {
    return this.serial(async () => {
      if (!this.nbKey || !this.session() || this.readOnly) return;
      await this.settle();
      let done = false;
      try {
        for (const p of this.pages({ binned: true })) {
          if (now - p.binned <= BIN_DAYS * DAY) continue;
          if (!await this.remove(p.id, p.write)) continue;
          delete this.index.pages[p.id];
          this.index.gone[p.id] = Math.max(now, p.at + 1);
          this.texts.delete(p.id);
          this.outbox.delete(p.id);
          delete this.ver[p.id];
          await this.kv.del(this.slot(`page:${p.id}`));
          done = true;
        }
      } catch (e) {
        if (!e.offline) throw e;
        this.emit('unsent');
      }
      if (!done) return;
      this.mark(this.ix.id);
      await this.saveState();
      await this.persist([], true);
    });
  }

  async read(id) {
    if (!this.texts.has(id)) {
      const kept = await this.kv.get(this.slot(`page:${id}`));
      if (kept && !this.texts.has(id)) this.texts.set(id, kept);
    }
    if (!this.texts.has(id)) {
      const got = await this.fetchPage(id, this.entry(id));
      if (!got) throw Object.assign(new Error('That page is not on the den yet.'), { missing: true });
      if (!this.texts.has(id)) await this.keepPage(id, got);
    }
    const page = clone(this.texts.get(id));
    if ('by' in page) page.by = this.claimed(id, page);
    return page;
  }

  async keepPage(id, { page, version }) {
    this.keepsWords(id, this.texts.get(id), page);
    this.texts.set(id, page);
    this.ver[id] = version;
    // Read-only, it is only shown: the tab that holds the notebook keeps it.
    if (this.readOnly) return;
    // Out of mine before the den's words are kept (persist says why).
    await this.dropWrote();
    await this.kv.put(this.slot(`page:${id}`), clone(page));
    await this.saveWrote();
    await this.kv.put(this.slot('ver'), { ...this.ver });
  }

  /// A page of this device's words replaced by the den's version stays this
  /// device's only while its words do (ticks aside) and it still names this device.
  keepsWords(id, had, page) {
    if (!this.wrote.has(id)) return;
    this.own(id, !!had && writer(page?.by) === this.client.me?.key && sameWords(had, page));
  }

  async versions(id) {
    this.entry(id);
    const r = await this.req('GET', `/notes/${id}/versions`);
    if (r.status === 404) return [];
    if (!r.ok) throw await this.failure(r);
    return (await r.json()).versions;
  }

  async readVersion(id, n) {
    const got = await this.fetchPage(id, this.entry(id), n);
    if (!got) throw new Error('That version is not on the den.');
    return got.page;
  }

  async restoreVersion(id, n) {
    const p = await this.readVersion(id, n);
    await this.edit(id, { title: p.title, text: p.text, tags: p.tags });
  }

  /// Every word of q, in a page's title, text or tags, on this device.
  search(q) {
    const words = String(q).toLowerCase().split(/\s+/).filter(Boolean);
    if (!words.length) return [];
    const out = [];
    for (const p of this.pages()) {
      const body = this.texts.get(p.id)?.text || '';
      const hay = `${p.title}\n${body}\n${p.tags.join(' ')}`.toLowerCase();
      if (!words.every((w) => hay.includes(w))) continue;
      const at = body.toLowerCase().indexOf(words[0]);
      const snippet = at < 0 ? p.title : `${at > 40 ? '…' : ''}${body.slice(Math.max(0, at - 40), at + 80).replace(/\s+/g, ' ')}${at + 80 < body.length ? '…' : ''}`;
      out.push({ id: p.id, title: p.title, snippet });
    }
    return out;
  }

  unsent() { return this.outbox.size; }

  // ---- Agents' notebooks (in the owner's own) -----------------------------

  /// The agents whose notebooks this one holds the keys of: { key (the
  /// agent's device key), nbKey (its notebook key, base64, as Notebook's
  /// `key` option takes it), at }, oldest first.
  agents() {
    return Object.entries(this.index.agents || {})
      .filter(([k, e]) => DEVICE.test(k) && typeof e?.key === 'string' && keyBytes(e.key) && !this.removing.some((r) => r.key === k && r.at > e.at))
      .map(([key, e]) => ({ key, nbKey: e.key, at: e.at }))
      .sort((a, b) => (a.at - b.at) || (a.key < b.key ? -1 : 1));
  }

  /// Whether a listed agent's notebook holds changes on this device that are
  /// not on the den: as kv says, so one not opened here yet (or still being
  /// opened) counts too.
  async agentsUnsent() {
    for (const a of this.agents()) {
      for (const name of ['outbox', 'carry']) {
        const list = await this.kv.get(`nba:${a.key}:${name}`);
        if (Array.isArray(list) && list.length) return true;
      }
    }
    return false;
  }

  /// An agent's notebook key, kept in this notebook's index (sealed, so every
  /// device of this notebook has it). A notebook is made first if there is none.
  async addAgent(agent, nbKey) {
    this.mine();
    if (!DEVICE.test(agent)) throw new Error('That is not a device key.');
    if (!(nbKey instanceof Uint8Array) || nbKey.length !== 32) throw new Error('That is not a notebook key.');
    if (!this.nbKey) await this.create();
    const had = this.index.agents[agent];
    const key = b64(nbKey);
    if (had?.key === key) return;
    // Newer than its removal, if it was removed: listed again.
    this.index.agents[agent] = { key, at: Math.max(stamp(had), (this.index.gone[agent] ?? 0) + 1) };
    await this.changeIndex();
    // Another key than this device opened it with before: the next opening takes the new one.
    if (had) await this.kv.del(`nba:${agent}:key`);
  }

  /// An agent's notebook no longer listed, on every device of this notebook
  /// once they sync (its own notebook is the agent's, untouched). The key
  /// this device kept for opening it goes too; its pages kept here stay, so
  /// nothing written here and not yet sent is lost.
  /// In a tab that does not hold the notebook, the removal waits in kv
  /// (remove-agents) and the tab that holds it takes it (takeRemovals).
  async removeAgent(agent) {
    const had = this.index.agents[agent];
    if (this.readOnly) {
      // Recorded whatever this tab's copy of the index says: the tab that holds it decides.
      const list = ((await this.kv.get(this.slot('remove-agents'))) || []).filter((r) => r.key !== agent);
      this.removing = [...list, { key: agent, at: stamp(had) }].slice(-50);
      await this.kv.put(this.slot('remove-agents'), this.removing);
      this.emit('changed');
    } else if (had) {
      this.mine();
      delete this.index.agents[agent];
      this.index.gone[agent] = stamp(had);
      await this.changeIndex();
    }
    await this.kv.del(`nba:${agent}:key`);
  }

  /// Agents removed in another tab while this one held the notebook, taken
  /// out of the index now; one listed again since stays.
  async takeRemovals() {
    if (this.readOnly) return;
    if (this.unfinished) await this.settle();
    const list = (await this.kv.get(this.slot('remove-agents'))) || [];
    if (!list.length) return;
    let changed = false;
    for (const r of list) {
      const e = this.index.agents[r.key];
      if (!e || e.at >= r.at) continue;
      delete this.index.agents[r.key];
      this.index.gone[r.key] = Math.max(this.index.gone[r.key] ?? 0, r.at);
      changed = true;
    }
    if (changed) { this.mark(this.ix.id); await this.persist([], true); }
    await this.kv.del(this.slot('remove-agents'));
    this.removing = [];
  }

  // ---- A new key (an agent's notebook, when its owner changes) --------------

  /// Every page moves to a new key and new items: whoever held the key
  /// before reads nothing written from now on. Nothing goes up under the old
  /// key while a new one is due (push makes it first). The items of the key
  /// before are deleted on the den once the new ones are all there
  /// (rotated-from).
  rotate() {
    return this.serial(async () => {
      this.mine();
      if (await this.kv.get(this.slot('rotating'))) {
        // One already begun is the new key asked for: its key went to no one
        // yet. Finished from its record, never begun again.
        this.unfinished = true;
        await this.settle();
      } else {
        // Memory a failed one left behind is read again from kv before
        // another is made from it; if that fails, none is.
        await this.settle();
        if (!this.nbKey) return;
        await this.kv.put(this.slot('rotate'), true);
        this.rotateDue = true;
        await this.rotateNow();
      }
      await this.push();
    });
  }

  /// Whether a new key is due, as kv says (another part of the page may have
  /// asked for it before this notebook heard).
  async rotationDue() {
    this.rotateDue ||= !!(await this.kv.get(this.slot('rotate')));
    return this.rotateDue;
  }

  /// Page and index changes wait while a new key is made, and it waits for
  /// those on their way. A change naming a page by its id before the new key
  /// names it by its new one.
  async write(f, args) {
    while (this.rotating) await this.rotating;
    if (this.unfinished) await this.settle();
    // Through every new key since (an id may have moved more than once).
    args = args.map((x) => { while (typeof x === 'string' && this.moved.has(x)) x = this.moved.get(x); return x; });
    this.writes++;
    try {
      return await f.apply(this, args);
    } finally {
      if (--this.writes === 0) this.idle?.();
    }
  }

  /// The den's changes first (offline: an error, and the new key waits),
  /// then, with every change here held, the new key: first one record in kv
  /// (rotating), from which finishRotation makes the rest, so a crash at any
  /// point is finished on the next load.
  async rotateNow() {
    if (!this.nbKey) {
      await this.kv.del(this.slot('rotate'));
      this.rotateDue = false;
      return;
    }
    let done;
    this.rotating = new Promise((r) => { done = r; });
    try {
      while (this.writes) await new Promise((r) => { this.idle = r; });
      // One already begun: finished from its record, never begun again.
      if (await this.kv.get(this.slot('rotating'))) { this.unfinished = true; await this.settle(); return; }
      // Memory a failed one left behind is read again from kv first; a record
      // is never made from it.
      if (this.unfinished) await this.settle();
      if (!this.nbKey) return;
      await this.pull();
      for (const id of Object.keys(this.index.pages)) {
        try { await this.read(id); } catch (e) { if (!e.missing) throw e; }
      }
      const nbKey = newKey();
      // self: the one writer a page keeps under the new key (finishRotation).
      const r = { key: b64(nbKey), old: b64(this.nbKey), self: this.client.me?.key ?? null, index: { ...emptyIndex(), shelves: clone(this.index.shelves), agents: clone(this.index.agents), gone: clone(this.index.gone) }, map: {}, pages: {} };
      for (const [id, e] of Object.entries(this.index.pages)) {
        // Listed and on no den yet: its writer's index on the den has it, and the old items are read once more before they go.
        if (!(await this.kv.get(this.slot(`page:${id}`)))) continue;
        const ref = newPageRef();
        r.map[id] = ref.id;
        r.pages[id] = { key: e.key, write: e.write, v: this.ver[id] ?? 0, to: ref.id };
        r.index.pages[ref.id] = { ...clone(e), key: ref.key, write: ref.write };
      }
      await this.kv.put(this.slot('rotating'), r);
      // From here, a failure leaves this device's memory behind kv: it is
      // read again from kv, the record finished, before anything else runs.
      this.unfinished = true;
      await this.settle();
    } catch (e) {
      if (this.unfinished) await this.settle().catch(() => {});
      throw e;
    } finally {
      this.rotating = null;
      done();
    }
  }

  /// A new key's record left in kv (a failure part way, here or before a
  /// reload): finished, and this notebook read again from kv. One at a time.
  settle() {
    this.settling ??= (async () => {
      const r = await this.kv.get(this.slot('rotating'));
      if (!r && !this.unfinished) return;
      if (r) {
        await this.finishRotation(r);
        for (const [o, n] of Object.entries(r.map)) this.moved.set(o, n);
      }
      await this.load();
      this.unfinished = false;
      this.emit('changed');
    })().finally(() => { this.settling = null; });
    return this.settling;
  }

  /// A new key made from its record (rotating), here only: the pages under
  /// their new ids, the old items to delete, the new ids to send (the old ones
  /// stay named until the key changes), the new index, the key last, then
  /// what of the old key is left here. Each step may run again.
  /// A page keeps its writer only when it is this device (the agent): `by`
  /// is a claim anyone with the key before could make (a former owner, a
  /// device of theirs since unlinked or lost), so any other reads as none.
  async finishRotation(r) {
    const kv = this.kv;
    const ix = await indexOf(unb64(r.key));
    // A record from before self was kept: the device finishing it, which is the one that made it.
    const self = writer('self' in r ? r.self : this.client.me?.key);
    // Only a page whose words it wrote (mine): one merely naming it is someone's claim.
    const wrote = new Set((await kv.get(this.slot('mine'))) || []);
    for (const [o, n] of Object.entries(r.map)) {
      const p = await kv.get(this.slot(`page:${o}`));
      if (!p) continue;
      const keep = self && writer(p.by) === self && wrote.has(o);
      await kv.put(this.slot(`page:${n}`), keep ? p : { ...p, by: null });
      if (keep) wrote.add(n);
    }
    await kv.put(this.slot('mine'), [...wrote]);
    const from = (await kv.get(this.slot('rotated-from'))) || [];
    if (!from.some((b) => b.key === r.old)) await kv.put(this.slot('rotated-from'), [...from, { key: r.old, pages: r.pages }]);
    const ver = (await kv.get(this.slot('ver'))) || {};
    const outbox = new Set((await kv.get(this.slot('outbox'))) || []);
    for (const n of [...Object.values(r.map), ix.id]) { ver[n] ??= 0; outbox.add(n); }
    await kv.put(this.slot('ver'), ver);
    await kv.put(this.slot('outbox'), [...outbox]);
    await kv.put(this.slot('index'), clone(r.index));
    // The key last: once it is kept, everything it opens is kept too.
    await kv.put(this.slot('key'), r.key);
    const oix = await indexOf(unb64(r.old));
    for (const o of [...Object.keys(r.map), oix.id]) { delete ver[o]; outbox.delete(o); }
    await kv.put(this.slot('ver'), ver);
    await kv.put(this.slot('outbox'), [...outbox]);
    for (const o of Object.keys(r.map)) await kv.del(this.slot(`page:${o}`));
    for (const o of Object.keys(r.map)) wrote.delete(o);
    await kv.put(this.slot('mine'), [...wrote]);
    await kv.del(this.slot('keyed'));
    await kv.del(this.slot('rotate'));
    await kv.del(this.slot('rotating'));
  }

  /// The items of the keys before, deleted on the den, once everything of
  /// this key is there. What reached them since they were copied (from a
  /// device that still had the key) is read once, and kept here as a page of
  /// its own whose writer is unknown; then they go, the index first,
  /// whatever is written to them after.
  async dropRotated() {
    let from = (await this.kv.get(this.slot('rotated-from'))) || [];
    const save = async () => {
      if (from.length) await this.kv.put(this.slot('rotated-from'), from); else await this.kv.del(this.slot('rotated-from'));
      this.rotated = from.length > 0;
    };
    if (await this.kv.get(this.slot('rotating'))) return;
    const live = b64(this.nbKey);
    while (from.length) {
      const old = from[0];
      // Never this notebook's own key.
      if (old.key === live) { from = from.slice(1); await save(); continue; }
      const oix = await indexOf(unb64(old.key));
      // What a read before planned to keep and a stop left unkept.
      await this.keepOld(old, save);
      if (!old.read) {
        await this.readOld(old, oix, save);
        old.read = true;
        await save();
      }
      // The index first, at the version read: a device that still has the
      // key and writes to a page already gone then finds the notebook gone
      // too (conflict), and puts nothing back. One that changed the index
      // since (a new page) makes the den refuse: read again, then try again.
      // The pages left stay listed here until each is deleted.
      let tries = 0;
      while (await this.remove(oix.id, oix.write, old.ixv ?? undefined) === 'changed') {
        if (++tries >= OLD_TRIES) return;
        await this.readOld(old, oix, save);
      }
      // Each page at the version read, the same way: one written since is
      // read and kept before it goes.
      for (const [id, r] of Object.entries(old.pages)) {
        tries = 0;
        while (await this.remove(id, r.write, r.v) === 'changed') {
          if (++tries >= OLD_TRIES) return;
          await this.readOld(old, oix, save);
        }
        delete old.pages[id];
        await save();
      }
      from = from.slice(1);
      await save();
    }
  }

  /// The old index and what reached the old items since they were copied (or
  /// last read), kept here as pages of their own whose writer is unknown;
  /// old.pages then lists every old item, at the version read, and old.ixv
  /// the index's version. What is to be kept goes into the record first
  /// (r.copy, under the id it will have), so a stop at any point keeps each
  /// once (keepOld), and the versions read move only once it is kept.
  async readOld(old, oix, save) {
    const got = await this.fetchIndex(oix);
    for (const [id, e] of Object.entries(got?.index.pages || {})) if (!old.pages[id]) old.pages[id] = { key: e.key, write: e.write, v: 0 };
    const vs = await this.versionsOf(Object.keys(old.pages));
    for (const [id, r] of Object.entries(old.pages)) {
      if (r.copy || (vs[id] ?? 0) <= r.v) continue;
      const theirs = await this.fetchPage(id, r);
      if (!theirs) continue;
      const p = theirs.page;
      const to = r.to ?? null;
      const mine = to && this.texts.get(to);
      if (mine && mine.text === p.text && mine.title === p.title && JSON.stringify(mine.tags) === JSON.stringify(p.tags)) { r.v = theirs.version; continue; }
      r.copy = {
        ref: newPageRef(), v: theirs.version,
        title: [p.title, OTHER_COPY].filter(Boolean).join(' '),
        text: typeof p.text === 'string' ? p.text : '',
        tags: Array.isArray(p.tags) ? p.tags.filter((t) => typeof t === 'string') : [],
        shelf: (to && this.index.pages[to]?.shelf) ?? null,
      };
    }
    old.ixv = got ? got.version : null;
    await save();
    await this.keepOld(old, save);
  }

  /// The pages a read of the old items planned (r.copy), kept here once each
  /// (a second try finds its id listed), then the versions read moved on.
  async keepOld(old, save) {
    const planned = Object.values(old.pages).filter((r) => r.copy);
    if (!planned.length) return;
    const kept = [];
    for (const { copy: c } of planned) {
      if (this.index.pages[c.ref.id]) continue;
      // Whoever wrote it there had the key before: who that was is not known.
      kept.push(this.addPage({ title: c.title, text: c.text, shelf: c.shelf && this.index.shelves[c.shelf] ? c.shelf : null, tags: c.tags, ref: c.ref, by: null }));
    }
    // Kept here before anything goes.
    if (kept.length) await this.persist(kept, true);
    for (const r of planned) { r.v = r.copy.v; delete r.copy; }
    await save();
  }

  // ---- The backlog ----------------------------------------------------------

  /// Every checklist item on the pages (not the bin), open and done, in page
  /// order: { page, title, n, text, done, by }, n as toggleCheck counts it.
  /// A page listed but not on the den yet is left out until it is.
  async backlog() {
    const out = [];
    for (const p of this.pages()) {
      let page;
      try {
        page = await this.read(p.id);
      } catch (e) {
        if (e.missing || !this.index.pages[p.id]) continue;
        throw e;
      }
      for (const c of checks(page.text || '')) out.push({ page: p.id, title: p.title, n: c.n, text: c.text, done: c.done, by: page.by ?? null });
    }
    return out;
  }

  tick(id, n, text) { return this.check(id, n, text, true); }

  untick(id, n, text) { return this.check(id, n, text, false); }

  /// Item n of the page ticked (done) or not, only while it is still the item
  /// listed: one whose text differs now is refused. The page keeps its writer.
  async check(id, n, text, done) {
    this.mine();
    this.entry(id);
    await this.read(id);
    // Nothing waits from here to the change, so the text checked is the one changed.
    this.entry(id);
    const page = this.texts.get(id);
    const item = checks(page.text || '')[n];
    if (!item || item.text !== text) throw Object.assign(new Error(CHANGED), { changed: true });
    if (item.done === done) return;
    // A box ticked is no change of words: the page keeps its writer (by).
    this.texts.set(id, { ...page, v: 1, text: toggleCheck(page.text, n), at: stamp(page) });
    this.mark(id);
    await this.persist([id], false);
  }

  // ---- The den ------------------------------------------------------------

  session() { return this.client.sessionToken?.session; }

  async req(method, path, { body, json, headers = {} } = {}) {
    if (!this.session()) throw offline(null);
    const h = { authorization: `Bearer ${this.session()}`, ...headers };
    if (json !== undefined) { h['content-type'] = 'application/json'; body = JSON.stringify(json); }
    else if (body) h['content-type'] = 'application/octet-stream';
    try {
      return await this.http(`${this.client.base}${path}`, { method, headers: h, body, credentials: 'omit' });
    } catch (e) {
      throw offline(e);
    }
  }

  async failure(r) {
    let msg = `The den answered ${r.status}`;
    try { msg = (await r.json()).error || msg; } catch { /* no body */ }
    return Object.assign(new Error(msg), { status: r.status, offline: r.status === 401 });
  }

  /// A page as the den holds it (its newest version, or version v): null when it has none.
  async fetchPage(id, e, v) {
    const r = await this.req('GET', `/notes/${id}${v ? `?v=${v}` : ''}`);
    if (r.status === 404) return null;
    if (!r.ok) throw await this.failure(r);
    // No version, or not a whole one: an error (the change waits), never a version 0.
    const version = Number(r.headers.get('x-note-version'));
    if (!r.headers.get('x-note-version') || !Number.isSafeInteger(version) || version < 1) throw Object.assign(new Error(NO_VERSION), { offline: true });
    const page = await open(unb64(e.key), id, new Uint8Array(await r.arrayBuffer()));
    return { page, version };
  }

  async fetchIndex(ix) {
    const got = await this.fetchPage(ix.id, { key: b64(ix.key) });
    return got && { index: mergeIndex(emptyIndex(), got.page), version: got.version };
  }

  /// The most one sealed item may be on this den (/door/ways note_max).
  async noteMax() {
    const m = await this.client.noteMax?.();
    this.max = Number.isSafeInteger(m) && m > 0 ? m : Infinity;
    return this.max;
  }

  async put(id, write, obj, key) {
    const body = await seal(key, id, obj);
    // Larger than the den takes: not sent, and said so (a 413 without the trip).
    if (body.length > await this.noteMax()) return TOO_LARGE;
    return this.req('POST', `/notes/${id}`, {
      body,
      headers: { 'x-note-write': write, 'x-note-base': String(this.ver[id] ?? 0) },
    });
  }

  /// Deletes an item on the den; false when the den refuses (another write secret).
  /// version: deleted only while the item is at it; 'changed' when it is not.
  async remove(id, write, version) {
    const r = await this.req('POST', `/notes/${id}/delete`, { json: version === undefined ? { write } : { write, version } });
    if (r.ok) return true;
    if (r.status === 403) return false;
    if (r.status === 409 && version !== undefined) return 'changed';
    throw await this.failure(r);
  }

  async versionsOf(ids) {
    const out = {};
    for (let i = 0; i < ids.length; i += 500) {
      const r = await this.req('POST', '/notes/versions', { json: { ids: ids.slice(i, i + 500) } });
      if (!r.ok) throw await this.failure(r);
      Object.assign(out, (await r.json()).versions);
    }
    return out;
  }

  flush() { return this.serial(() => this.push()); }

  /// What changed on the den, fetched; then what changed here, sent.
  sync() { return this.serial(() => this.syncNow()); }

  async syncNow() {
    if (!this.nbKey || !this.session() || this.readOnly) return;
    await this.settle();
    if (!this.nbKey) return;
    try {
      await this.takeRemovals();
      if (await this.rotationDue()) await this.rotateNow(); else await this.pull();
    } catch (e) {
      if (!e.offline) throw e;
      this.emit('unsent');
      return;
    }
    await this.push();
  }

  async pull() {
    let changed = false;
    const iv = (await this.versionsOf([this.ix.id]))[this.ix.id] ?? 0;
    if (!iv && (this.ver[this.ix.id] ?? 0) > 0 && this.prefix.startsWith('nba:')) {
      await this.vanish();
      return;
    }
    if (!iv && (this.ver[this.ix.id] ?? 0) > 0) {
      // The den had this notebook and has it no more (deleted from another
      // device, or lost): this device's copy goes up again, all of it.
      await this.resend();
      this.emit('unsent');
      return;
    }
    if (iv && iv !== (this.ver[this.ix.id] ?? 0)) {
      const got = await this.fetchIndex(this.ix);
      if (got) {
        await this.absorb(got.index);
        this.ver[this.ix.id] = got.version;
        await this.kv.put(this.slot('index'), clone(this.index));
        changed = true;
      }
    }
    const ids = Object.keys(this.index.pages);
    const vs = await this.versionsOf(ids);
    for (const id of ids) {
      if (!vs[id] || vs[id] === (this.ver[id] ?? 0) || this.outbox.has(id) || !this.index.pages[id]) continue;
      const got = await this.fetchPage(id, this.index.pages[id]);
      // Changed here while it was on its way: the next flush settles it.
      if (!got || this.outbox.has(id)) continue;
      await this.keepPage(id, got);
      changed = true;
    }
    await this.saveState();
    if (changed) this.emit('changed');
  }

  /// An agent's notebook gone from the den (it has a new key, or it was
  /// deleted): its own copy is the agent's to send, never this device's.
  /// What was written here stays here. 'stop': push sends nothing more.
  async vanish() {
    this.vanished = true;
    await this.kv.put(this.slot('vanished'), true);
    this.emit('gone');
    return 'stop';
  }

  /// The index and every page, to go up again as new items (the den lost
  /// them, or Delete account took them off and then failed).
  async resend() {
    if (!this.nbKey || this.readOnly) return;
    for (const id of [this.ix.id, ...Object.keys(this.index.pages)]) {
      this.ver[id] = 0;
      this.mark(id);
    }
    await this.saveState();
    this.emit('changed');
    this.schedule();
  }

  /// Pages first, then the index that lists them.
  async push() {
    if (!this.nbKey || !this.session() || this.readOnly) return;
    await this.settle();
    if (!this.nbKey) return;
    if (this.vanished || await this.kv.get(this.slot('vanished'))) { this.vanished = true; return; }
    // Nothing goes up under a key whose new one is due: the new one first.
    if (await this.rotationDue()) {
      try {
        await this.rotateNow();
      } catch (e) {
        if (!e.offline) throw e;
        this.emit('unsent');
        return;
      }
    }
    if (!this.outbox.size && !this.rotated) return;
    clearTimeout(this.timer);
    const before = this.outbox.size;
    const { ix } = this;
    try {
      // A new page of an agent's notebook whose index the den had and has no
      // more (a new key): it would stay on the den listed nowhere.
      if (this.prefix.startsWith('nba:') && (this.ver[ix.id] ?? 0) > 0
          && [...this.outbox].some((id) => id !== ix.id && !(this.ver[id] ?? 0))
          && !(await this.versionsOf([ix.id]))[ix.id]) {
        await this.vanish();
        return;
      }
      const tried = new Set();
      for (let id; (id = [...this.outbox].find((x) => x !== ix.id && !tried.has(x)));) {
        tried.add(id);
        // A new key asked for meanwhile: nothing more under this one.
        if (await this.rotationDue()) return;
        if (await this.pushPage(id) === 'stop') return;
        await this.saveState();
      }
      if (await this.rotationDue()) return;
      if (this.outbox.has(ix.id)) await this.pushIndex();
      if (!this.outbox.size && this.rotated) await this.dropRotated();
    } catch (e) {
      if (!e.offline) throw e;
      this.emit('unsent');
    } finally {
      await this.saveState();
    }
    if (this.outbox.size !== before) this.emit('changed');
  }

  async pushPage(id) {
    const e = this.index.pages[id];
    const page = this.texts.get(id);
    if (!e || !page) { this.outbox.delete(id); return; }
    const gen = this.gen.get(id);
    const r = await this.put(id, e.write, page, unb64(e.key));
    if (r.ok) {
      this.ver[id] = (await r.json()).version;
      this.sent(id, gen);
      return;
    }
    if (r.status === 409 || r.status === 403) return this.conflict(id, r.status);
    if (r.status === 429 || r.status === 507) {
      this.emit(r.status === 429 ? 'quota' : 'full');
      return 'stop';
    }
    // Too large: kept here, until it is shorter. Anything else: tried again on the next flush.
    this.emit(r.status === 413 ? 'large' : 'unsent', id);
  }

  /// Another device wrote this page first. The den's text stays as the page;
  /// this device's text becomes "<title> (copy from this device)" beside it.
  async conflict(id, status) {
    const e = this.index.pages[id];
    const theirs = status === 409 ? await this.fetchPage(id, e) : null;
    const mine = this.texts.get(id);
    if (status === 409 && !theirs) {
      // An agent's notebook gone from the den with it (a new key, or deleted):
      // nothing goes up again from here (pull says the same), so a device
      // that held the key before brings back none of the old items.
      if (this.prefix.startsWith('nba:') && !(await this.versionsOf([this.ix.id]))[this.ix.id]) return this.vanish();
      // The den no longer has it: it goes up again as a new item.
      this.ver[id] = 0;
      return;
    }
    if (theirs && theirs.page.text === mine.text && theirs.page.title === mine.title
        && JSON.stringify(theirs.page.tags) === JSON.stringify(mine.tags)) {
      // The den kept this device's last write; only its answer was lost.
      this.ver[id] = theirs.version;
      this.outbox.delete(id);
      return;
    }
    // Its words are whoever's last changed them here (this device's, when it did; a tick does not count).
    const own = this.wrote.has(id) && writer(mine.by) === this.client.me?.key;
    const title = [mine.title, COPY].filter(Boolean).join(' ');
    // The copy is planned under this page's id (conflicts) before it is kept,
    // so the same conflict met again after a stop makes none twice: the
    // planned copy is used while it is listed out of the bin with these words,
    // and made under its planned id while it is not listed yet. Any other
    // page, whatever its words, is never taken for it.
    const plans = (await this.kv.get(this.slot('conflicts'))) || {};
    const plan = plans[id];
    const listed = plan && this.index.pages[plan.id];
    const t = listed && this.texts.get(plan.id);
    const kept = t && !listed.binned && t.title === title && t.text === mine.text
      && JSON.stringify(t.tags) === JSON.stringify(mine.tags);
    let copy = kept ? plan.id : null;
    if (!copy) {
      const ref = plan && !listed && !this.index.gone[plan.id] ? plan : newPageRef();
      if (ref !== plan) {
        // Plans of pages no longer waiting to go up are done with.
        for (const x of Object.keys(plans)) if (!this.outbox.has(x)) delete plans[x];
        plans[id] = ref;
        await this.kv.put(this.slot('conflicts'), plans);
      }
      copy = this.addPage({ title, text: mine.text, shelf: e.shelf, tags: mine.tags, order: e.order, by: this.claimed(id, mine), own, ref });
    }
    const gen = this.gen.get(id);
    if (theirs) {
      this.keepsWords(id, mine, theirs.page);
      this.texts.set(id, theirs.page);
      this.ver[id] = theirs.version;
      Object.assign(e, { title: theirs.page.title, tags: [...theirs.page.tags], at: stamp(e) });
    } else {
      // Refused outright (403): the id is not this notebook's to write, so the copy takes its place.
      delete this.index.pages[id];
      this.index.gone[id] = stamp(e);
      this.texts.delete(id);
      delete this.ver[id];
    }
    // The copy and the index that lists it are kept first, the den's text
    // over the page only then; the page stays in the outbox until both are:
    // a stop before then sends this device's words again (and meets the
    // conflict again, which finds the copy kept), never loses them.
    await this.persist([copy], true);
    if (theirs) await this.persist([id]);
    if (this.gen.get(id) === gen) this.outbox.delete(id);
    if (!theirs) await this.kv.del(this.slot(`page:${id}`));
    await this.saveState();
    // The conflict done: its plan goes (one left by a stop here is done with
    // later, or finds its copy holding these words already).
    const left = (await this.kv.get(this.slot('conflicts'))) || {};
    delete left[id];
    if (Object.keys(left).length) await this.kv.put(this.slot('conflicts'), left); else await this.kv.del(this.slot('conflicts'));
    // The copy, and the page whose editor now shows the den's text.
    this.emit('conflict', copy, { page: id });
  }

  async pushIndex() {
    // One index throughout, though adopt and recover wait for this anyway.
    const { ix } = this;
    for (let i = 0; i < INDEX_TRIES; i++) {
      const gen = this.gen.get(ix.id);
      const r = await this.put(ix.id, ix.write, this.index, ix.key);
      if (this.ix !== ix) return;
      if (r.ok) {
        this.ver[ix.id] = (await r.json()).version;
        this.sent(ix.id, gen);
        return;
      }
      if (r.status === 429 || r.status === 507) return this.emit(r.status === 429 ? 'quota' : 'full');
      if (r.status !== 409) return this.emit(r.status === 413 ? 'large' : 'unsent', ix.id);
      // Another device changed the index: both, merged, then try again.
      const got = await this.fetchIndex(ix);
      if (this.ix !== ix) return;
      // An agent's notebook gone from the den: never put back from here.
      if (!got && this.prefix.startsWith('nba:')) { await this.vanish(); return; }
      if (got) await this.absorb(got.index);
      this.ver[ix.id] = got ? got.version : 0;
      await this.kv.put(this.slot('index'), clone(this.index));
    }
    this.emit('unsent', ix.id);
  }

  /// Every page and the index, deleted on the den (Delete account). What other
  /// devices added is fetched first, so it goes too. This device's copy stays
  /// until the device itself is wiped (resend puts it back up). A failure
  /// part way puts all of it back up: the den may have lost some already.
  /// `only`: the index id the person was asked about (null: there was none);
  /// another (a waiting key taken since) deletes nothing.
  deleteAll(only) {
    return this.serial(async () => {
      if (!this.nbKey && !this.unfinished) return;
      this.mine();
      await this.settle();
      if (!this.nbKey) return;
      if (only !== undefined && this.ix?.id !== only) throw new Error('The notebook changed meanwhile: try again.');
      clearTimeout(this.timer);
      try {
        await this.pull();
        for (const [id, e] of Object.entries(this.index.pages)) {
          if (!await this.remove(id, e.write)) throw new Error('The den would not delete a page of this notebook.');
        }
        await this.remove(this.ix.id, this.ix.write);
        // The indexes this device left, last: their pages are in this one, so
        // a failure before here leaves them, and former in kv, as they were.
        for (const f of this.former) await this.remove(f.id, f.write);
        // And the items of the keys before, not yet deleted.
        for (const old of (await this.kv.get(this.slot('rotated-from'))) || []) {
          for (const [id, r] of Object.entries(old.pages)) await this.remove(id, r.write);
          const oix = await indexOf(unb64(old.key));
          await this.remove(oix.id, oix.write);
        }
        await this.kv.del(this.slot('rotated-from'));
        await this.kv.del(this.slot('rotate'));
        this.rotated = false;
        this.rotateDue = false;
      } catch (e) {
        await this.resend();
        throw e;
      }
      this.former = [];
      await this.kv.put(this.slot('former'), []);
      this.outbox.clear();
      this.ver = {};
      await this.saveState();
    });
  }
}

// Every change of a page or the index, through the write gate (a new key
// waits for them, and they for it).
for (const name of ['newShelf', 'renameShelf', 'moveShelf', 'removeShelf', 'newPage', 'edit', 'move', 'bin', 'restore', 'check', 'addAgent', 'removeAgent']) {
  const f = Notebook.prototype[name];
  Notebook.prototype[name] = function gated(...args) { return this.write(f, args); };
}
