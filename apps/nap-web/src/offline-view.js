// The Offline payments view: lock, unlock, pay, receive, and the queue.
//
// Offline payments are final only once synced, and until then the named
// witness is what stops a double spend. Both are said inline, on the view,
// where a holder decides — not behind a tip. Every signature here waits for
// a card showing the exact fields (S13) and an Approve the holder gave.

import QRCode from 'qrcode';
import { x25519 } from '@noble/curves/ed25519.js';
import { hex, nullifierOf, unhex } from './object.js';
import {
  MARGIN, checkRequest, epochTime, fetchLockProof, lockIntent, lockPlan, noteCommitment, offlineKey, offlineNow, offlineQueue,
  openReceived, payOffline, paymentRequest, settleCoins, syncQueue, syncRoots, unlockIntent, verifyPackage,
} from './offline.js';
import { checkedUrl } from './secure-url.js';
import { describe, typedIntent } from './typed-intent.js';
import { officialLabels } from './official.js';
import { approveGuard } from './approve-guard.js';

const EPOCHS_PER_DAY = 8_640n;
/// A lock sent whose reply never came is looked for in the snapshots for
/// this long (two hours of epochs), then taken as never made.
const PENDING_EPOCHS = 720;
const esc = (s) => String(s).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const short = (s) => `${String(s).slice(0, 8)}…${String(s).slice(-6)}`;

export function offlineSection() {
  return `<section class="activity offline">
    <div class="section-title"><h2>Offline payments</h2><span id="off-status">—</span></div>
    <p class="notice show" id="off-risk">Payments made or received offline are final only once synced. Until then, the witness named here is what stops a note being paid twice. Sync before the epoch shown on each payment.</p>
    <div class="account-card off-card" id="off-card" hidden></div>
    <div class="account-card"><div>
      <span>Witness</span><code id="off-witness">None set</code>
      <p class="muted" id="off-bond"></p>
      <label class="visually-hidden" for="off-witness-id">Witness ID</label><input id="off-witness-id" class="withdraw-input" autocomplete="off" spellcheck="false" placeholder="Witness ID (64 hex)">
      <label class="visually-hidden" for="off-witness-urls">Witness addresses</label><input id="off-witness-urls" class="withdraw-input" autocomplete="off" spellcheck="false" placeholder="Witness addresses, comma-separated (https://…)">
      <p class="muted">A witness request carries your notes' amounts, so witness addresses must use https:// (plain http:// only to this device).</p>
      <button class="quiet" id="off-witness-save">Save witness</button>
    </div></div>
    <form class="account-card" id="off-lock"><div>
      <span>Lock ZEC for offline use</span>
      <label class="visually-hidden" for="off-lock-amount">Amount</label><input id="off-lock-amount" class="withdraw-input" inputmode="decimal" autocomplete="off" placeholder="0.0 ZEC">
      <label>Until <select id="off-lock-days"><option value="1">1 day</option><option value="3">3 days</option><option value="7" selected>7 days</option><option value="14">14 days</option></select></label>
      <p class="muted">Locked notes move only through the witness until the lock ends; then you can unlock them yourself.</p>
    </div><div><button class="primary" type="submit">Lock <span>→</span></button></div></form>
    <div class="account-card"><div><span>Locked</span><b id="off-locked">—</b><p class="muted" id="off-locked-note"></p></div><div><button class="quiet" id="off-sync">Sync</button><button class="quiet" id="off-unlock" hidden>Unlock</button></div></div>
    <div class="account-card"><div>
      <span>Pay</span>
      <label class="visually-hidden" for="off-pay-request">Payment request</label><textarea id="off-pay-request" rows="3" placeholder="Paste the recipient's request"></textarea>
      <button class="primary" id="off-pay">Pay <span>→</span></button>
      <label class="visually-hidden" for="off-pay-out">Payment to hand over</label><textarea id="off-pay-out" rows="3" readonly hidden></textarea>
      <button class="quiet" id="off-pay-copy" hidden>Copy payment</button>
    </div></div>
    <div class="account-card"><div>
      <span>Receive</span>
      <label class="visually-hidden" for="off-recv-amount">Amount</label><input id="off-recv-amount" class="withdraw-input" inputmode="decimal" autocomplete="off" placeholder="0.0 ZEC">
      <button class="quiet" id="off-recv-ask">Show request</button>
      <label class="visually-hidden" for="off-recv-request">Your request</label><textarea id="off-recv-request" rows="3" readonly hidden></textarea>
      <canvas id="off-recv-qr" width="164" height="164" hidden></canvas>
      <label class="visually-hidden" for="off-recv-pkg">Payment received</label><textarea id="off-recv-pkg" rows="3" placeholder="Paste the payment you were handed"></textarea>
      <button class="primary" id="off-recv-check">Check payment <span>→</span></button>
      <p class="muted" id="off-recv-result" role="status"></p>
      <button class="primary" id="off-recv-accept" hidden>Accept</button>
    </div></div>
    <div class="section-title"><h2>Queued</h2><span id="off-queue-count">—</span></div>
    <ul class="log" id="off-queue"></ul>
  </section>`;
}

/// One part of a signed field, as Connect's sign card draws it: the official
/// badge its own element, a name last and quoted (already `safeName`d).
function partHtml(p) {
  if ('text' in p) return esc(p.text);
  if (p.you) return '<b>you</b>';
  return `<code class="cn-id">${esc(p.id)}</code>${p.official ? ' <span class="cn-badge">official</span>' : ''}${p.name ? ` <span class="cn-name">"${esc(p.name)}"</span>` : ''}`;
}

/// What a queue entry's state means, in a line.
export function queueStateText(e) {
  if (e.state === 'queued') return `Queued · sync before epoch ${e.expires}${e.why ? ` · last try: ${e.why}` : ''}`;
  if (e.state === 'synced') return 'Synced';
  if (e.state === 'unconfirmed') return 'Unconfirmed: the chain had already seen this payment and Nap cannot read whether it applied. Check your balance.';
  return `Refused: ${e.why || 'no reason given'}`;
}

/// `ctx`: config, identity, root, note(text, bad), freshHeld(), submitIntent(bytes),
/// status() → { epoch }, split(amountWad) (send that much to yourself as one
/// note), parseAmount(text) → WAD bigint, wadText(wad), storage, copy(text, said).
export function bindOffline(ctx) {
  const { config, identity, root, storage } = ctx;
  const base = offlineKey(config.chain, identity.accountHex);
  const queue = offlineQueue(storage, `${base}.queue`);
  const load = () => { try { return JSON.parse(storage.getItem(base) || '{}'); } catch { return {}; } };
  const save = (s) => { try { storage.setItem(base, JSON.stringify(s)); } catch { /* this tab only */ } };
  const rootsKey = `${base}.roots`;
  const roots = () => { try { return JSON.parse(storage.getItem(rootsKey) || '{"roots":[],"epoch":0}'); } catch { return { roots: [], epoch: 0 }; } };
  const $ = (id) => root.querySelector(`#${id}`);
  const ownViewing = x25519.getPublicKey(identity.viewing);
  const labels = (() => {
    const o = officialLabels(config.chain);
    return { name: (a) => (a === config.zecAsset ? 'ZEC.zy' : o.name(a)), official: (a) => a === config.zecAsset || o.official(a) };
  })();
  const when = (epoch) => { const d = epochTime(roots(), epoch); return d ? ` (about ${d.toLocaleString()})` : ''; };
  let pending = null;

  // --- The card: every field, then Approve (NAP-4's guard) or Cancel -------
  const attentive = () => document.hasFocus() && document.visibilityState === 'visible';
  const guard = approveGuard({ focused: attentive });
  window.addEventListener('blur', () => guard.blur());
  window.addEventListener('focus', () => guard.focus());
  window.addEventListener('pointermove', () => guard.move(), true);
  window.addEventListener('pointerdown', (event) => guard.down({ pointerType: event.pointerType }), true);
  let answer = null;
  /// Show `card` ({ title, facts: [[label, text]], rows (typed), warn, note,
  /// extra: { label, value } }) and resolve to true (Approve), false, or
  /// `extra.value`.
  const ask = (card) => new Promise((resolve) => {
    answer?.(false);
    answer = resolve;
    const box = $('off-card');
    box.innerHTML = `<div>
      <span>${esc(card.title)}</span>
      <dl class="rows">${card.facts.map(([k, v]) => `<dt>${esc(k)}</dt><dd><code>${esc(v)}</code></dd>`).join('')}</dl>
      ${card.warn ? `<p class="notice show bad">${esc(card.warn)}</p>` : ''}
      <p class="muted">The fields Nap signs, read from the intent itself:</p>
      <dl class="rows cn-sign">${card.rows.map((r) => `<dt>${esc(r.label)}</dt><dd>${r.parts.map(partHtml).join('')}</dd>`).join('')}</dl>
      <p class="muted">${esc(card.note || '')}</p>
    </div><div>
      <button class="primary" id="off-card-yes">Approve <span>→</span></button>
      ${card.extra ? `<button class="quiet" id="off-card-extra">${esc(card.extra.label)}</button>` : ''}
      <button class="quiet" id="off-card-no">Cancel</button>
    </div>`;
    box.hidden = false;
    guard.drawn();
    const done = (v) => { if (answer !== resolve) return; answer = null; box.hidden = true; box.innerHTML = ''; resolve(v); };
    $('off-card-yes').onclick = (event) => { if (guard.click({ keyboard: event.detail === 0 })) done(true); };
    $('off-card-no').onclick = () => done(false);
    if (card.extra) $('off-card-extra').onclick = () => done(card.extra.value);
    box.scrollIntoView?.({ block: 'nearest' });
  });
  const typedRows = (bytes, validUntilEpoch) => describe(typedIntent(bytes), { me: identity.accountHex, ...labels, validUntilEpoch }).rows;

  const render = () => {
    const s = load();
    const w = s.witness;
    $('off-witness').textContent = w ? `${short(w.id)}${w.urls?.length ? ` · ${w.urls.length} address${w.urls.length > 1 ? 'es' : ''}` : ''}` : 'None set';
    const bond = (s.coins || []).find((c) => c.proof)?.proof?.bond;
    $('off-bond').textContent = bond
      ? `Bond ${ctx.wadText(BigInt(bond.remaining))} ZEC until epoch ${bond.until_epoch}; ${bond.threshold} of ${bond.keys.length} keys must sign. The bond covers a witness key that signs twice, not the witness's own keys acting together. Use a witness whose keys are held by different people.`
      : '';
    const coins = (s.coins || []).filter((c) => !w || c.lock.witness === w.id);
    const total = coins.reduce((t, c) => t + BigInt(c.note.amount), 0n);
    $('off-locked').textContent = `${ctx.wadText(total)} ZEC`;
    const soonest = coins.reduce((m, c) => (m === null || c.lock.expires_at_epoch < m ? c.lock.expires_at_epoch : m), null);
    const unproven = coins.filter((c) => !c.proof && !c.origin && !c.pending).length;
    const unsure = coins.filter((c) => c.pending).length;
    $('off-locked-note').textContent = coins.length
      ? `${coins.length} note${coins.length > 1 ? 's' : ''}; the first lock ends at epoch ${soonest}${when(soonest)}.${unproven ? ` ${unproven} not ready offline yet: sync after the next snapshot (up to an hour).` : ''}${unsure ? ` ${unsure} lock${unsure > 1 ? 's' : ''} sent with no answer: sync to confirm.` : ''}`
      : 'Nothing locked.';
    const r = roots();
    $('off-status').textContent = r.roots.length ? `synced at epoch ${r.epoch}` : 'not synced';
    const q = queue.list();
    $('off-queue-count').textContent = String(q.filter((e) => e.state === 'queued').length);
    $('off-queue').innerHTML = q.length
      ? q.slice().reverse().map((e, i) => `<li><b>${e.role === 'sent' ? 'Paid' : 'Received'} ${esc(ctx.wadText(BigInt(e.amount || 0)))} ZEC</b><span>${esc(queueStateText(e))}</span>${e.state === 'queued' ? '' : `<button class="quiet" data-off-remove="${q.length - 1 - i}">Remove</button>`}</li>`).join('')
      : '<li class="muted">Nothing queued.</li>';
    root.querySelectorAll('[data-off-remove]').forEach((b) => {
      b.onclick = () => { const e = queue.list()[Number(b.dataset.offRemove)]; if (e && e.state !== 'queued') { queue.remove(e.frame); render(); } };
    });
  };

  $('off-witness-save').onclick = () => {
    try {
      const id = $('off-witness-id').value.trim().toLowerCase();
      if (!/^[0-9a-f]{64}$/.test(id)) throw new Error('A witness ID is 64 hex characters.');
      const urls = $('off-witness-urls').value.split(',').map((u) => u.trim()).filter(Boolean);
      for (const u of urls) checkedUrl(u, 'A witness address');
      const s = load(); s.witness = { id, urls }; save(s); render();
      ctx.note('Witness saved.');
    } catch (err) { ctx.note(err.message, true); }
  };

  /// Lock `want`: exactly that when the notes allow, else say so and offer to
  /// make an exact note first. The card shows the notes and total.
  const lock = async (want) => {
    const s = load();
    if (!s.witness) throw new Error('Set a witness first.');
    const locked = new Set((s.coins || []).map((c) => c.commitment));
    const held = (await ctx.freshHeld()).filter((h) => h.asset === config.zecAsset && !locked.has(h.commitment) && h.nonce);
    const plan = lockPlan(held, want);
    if (!plan) throw new Error('Not that much ZEC in apps.');
    const { epoch } = await ctx.status();
    const expiresAt = BigInt(epoch) + EPOCHS_PER_DAY * BigInt($('off-lock-days').value);
    const notes = plan.picked.map((h) => ({ commitment: h.commitment, nullifier: hex(nullifierOf(identity.nullifier, unhex(h.commitment))) }));
    const bytes = lockIntent({ owner: identity.accountHex, witness: s.witness.id, expiresAt, notes });
    const answer = await ask({
      title: 'Lock for offline use',
      facts: [
        ['Amount asked', `${ctx.wadText(want)} ZEC`],
        ['Amount locked', `${ctx.wadText(plan.sum)} ZEC`],
        ...plan.picked.map((h, i) => [`Note ${i + 1}`, `${ctx.wadText(h.amount)} ZEC`]),
        ['Witness', s.witness.id],
        ['Until', `epoch ${expiresAt}${when(expiresAt)}`],
      ],
      warn: plan.exact ? '' : `Your notes do not add up to ${ctx.wadText(want)} ZEC. This locks ${ctx.wadText(plan.sum)} ZEC, all of it unspendable except through the witness until the lock ends. Make an exact note first to lock only what you asked.`,
      rows: typedRows(bytes, BigInt(epoch) + 100n),
      note: 'Locked notes can be spent only through the witness until the lock ends.',
      extra: plan.exact ? null : { label: 'Make an exact note first', value: 'split' },
    });
    if (answer === 'split') {
      await ctx.split(want);
      ctx.note(`Sent ${ctx.wadText(want)} ZEC to yourself as one note. Lock again once it arrives.`);
      return;
    }
    if (answer !== true) { ctx.note('Not locked. Nothing was signed.'); return; }
    // Written before it is sent: if the reply is lost, the lock may be on the
    // chain, and its notes must stay out of ordinary sends until a sync knows.
    const coins = plan.picked.map((h, i) => ({
      commitment: h.commitment,
      note: { asset: h.asset, amount: h.amount.toString(), owner: identity.accountHex, nonce: h.nonce },
      lock: { owner: identity.accountHex, witness: s.witness.id, expires_at_epoch: Number(expiresAt), nullifier: notes[i].nullifier },
      pending: true, sentAt: Number(epoch),
    }));
    save({ ...s, coins: [...(s.coins || []), ...coins] });
    try {
      await ctx.submitIntent(bytes);
    } catch (err) {
      if (!/may have gone through/.test(err.message)) {
        const now = load(); now.coins = (now.coins || []).filter((c) => !coins.some((x) => x.commitment === c.commitment)); save(now);
      }
      render();
      throw err;
    }
    const done = load();
    for (const c of done.coins || []) if (coins.some((x) => x.commitment === c.commitment)) delete c.pending;
    save(done); render();
    ctx.note(`Locked ${ctx.wadText(plan.sum)} ZEC until epoch ${expiresAt}. Ready for offline use after the next snapshot; sync then.`);
  };
  $('off-lock').onsubmit = async (e) => {
    e.preventDefault();
    try { await lock(ctx.parseAmount($('off-lock-amount').value.trim())); } catch (err) { ctx.note(err.message, true); }
  };

  /// Unlock every one of this wallet's locks that has ended (owner only).
  $('off-unlock').onclick = async () => {
    try {
      const s = load();
      const { epoch } = await ctx.status();
      const ended = (s.coins || []).filter((c) => c.lock.owner === identity.accountHex && !c.pending && BigInt(c.lock.expires_at_epoch) < BigInt(epoch)).slice(0, 16);
      if (!ended.length) throw new Error('No lock has ended yet.');
      const bytes = unlockIntent(identity.accountHex, ended.map((c) => c.commitment));
      const ok = await ask({
        title: 'Unlock',
        facts: [['Notes', String(ended.length)], ['Amount', `${ctx.wadText(ended.reduce((t, c) => t + BigInt(c.note.amount), 0n))} ZEC`]],
        rows: typedRows(bytes, BigInt(epoch) + 100n),
        note: 'The notes become ordinary notes again, spendable without the witness.',
      });
      if (!ok) { ctx.note('Not unlocked. Nothing was signed.'); return; }
      await ctx.submitIntent(bytes);
      const now = load(); now.coins = (now.coins || []).filter((c) => !ended.some((x) => x.commitment === c.commitment)); save(now);
      render();
      ctx.note(`Unlocked ${ended.length} note${ended.length > 1 ? 's' : ''}.`);
    } catch (err) { ctx.note(err.message, true); }
  };

  $('off-sync').onclick = async () => {
    try {
      const r = await syncRoots(config.rpcUrl, storage, rootsKey);
      if (!r.active) throw new Error('Offline payments are not active on this chain yet.');
      const s = load();
      for (const c of s.coins || []) {
        if (c.proof || c.origin) continue;
        try { c.proof = await fetchLockProof(config.rpcUrl, c.note); delete c.pending; } catch { /* not under a snapshot yet */ }
      }
      // A lock sent with no answer that no snapshot has shown in two hours
      // was never made: its notes are free again.
      s.coins = (s.coins || []).filter((c) => !(c.pending && !c.proof && Number(r.epoch) > Number(c.sentAt || 0) + PENDING_EPOCHS));
      save(s);
      const done = await syncQueue(queue, config.rpcUrl);
      const settled = settleCoins(load().coins, queue.list());
      if (settled.settled.length) {
        const now = load(); now.coins = settled.coins; save(now);
        for (const f of settled.settled) queue.set(f, { settled: true });
      }
      const ended = (load().coins || []).some((c) => !c.pending && BigInt(c.lock.expires_at_epoch) < BigInt(r.epoch));
      $('off-unlock').hidden = !ended;
      render();
      const count = (st) => done.filter((d) => d.state === st).length;
      const offline = done.some((d) => d.offline);
      ctx.note(`Synced at epoch ${r.epoch}.${done.length ? ` ${count('synced')} settled, ${count('refused')} refused, ${count('unconfirmed')} unconfirmed${offline ? '; the rest wait for a connection' : ''}.` : ''}`, count('refused') + count('unconfirmed') > 0 || offline);
    } catch (err) { ctx.note(err.message, true); }
  };

  $('off-recv-ask').onclick = async () => {
    const s = load();
    try {
      if (!s.witness) throw new Error('Set the witness you accept first.');
      const amount = ctx.parseAmount($('off-recv-amount').value.trim());
      const req = paymentRequest({ chain: config.chain, witness: s.witness.id, asset: config.zecAsset, amount, identity, viewing: ownViewing });
      s.requests = [...(s.requests || []), req].slice(-20);
      save(s);
      const text = JSON.stringify(req);
      $('off-recv-request').value = text; $('off-recv-request').hidden = false;
      $('off-recv-qr').hidden = false;
      QRCode.toCanvas($('off-recv-qr'), text, { width: 164, margin: 1, color: { dark: '#1f2428', light: '#f8f2e4' } });
    } catch (err) { ctx.note(err.message, true); }
  };

  $('off-recv-check').onclick = async () => {
    $('off-recv-accept').hidden = true; pending = null;
    const out = $('off-recv-result');
    try {
      const pkg = JSON.parse($('off-recv-pkg').value.trim());
      const s = load();
      const last = pkg.hops?.[pkg.hops.length - 1];
      const req = (s.requests || []).find((r) => last?.body?.outputs?.some((o) => o.nullifier === r.nullifier));
      if (!req) throw new Error('This payment is not for a request this wallet showed.');
      // "Now" is the latest the chain can be, from the last sync and this
      // device's clock: a stale sync is "Sync first", never a pass (WAL-5).
      const r = roots();
      const clock = offlineNow(r);
      if (clock.stale) throw new Error(clock.stale);
      const v = await verifyPackage({ chain: config.chain, pkg, roots: r.roots, expected: { note: req.note, nullifier: req.nullifier }, now: clock.now, margin: MARGIN });
      if (!v.ok) throw new Error(v.why);
      const mine = last.body.outputs.find((o) => o.nullifier === req.nullifier);
      const opened = openReceived(mine, identity.viewing);
      if (!opened || opened.amount !== req.note.amount) throw new Error('The note sealed to you does not open to the amount asked.');
      out.textContent = `${ctx.wadText(BigInt(req.note.amount))} ZEC, not final until synced. Witness ${short(v.witness)} (${v.threshold} of ${v.keys} keys, bond ${ctx.wadText(BigInt(v.bond.remaining))} ZEC). Sync before epoch ${v.expiresAt}${when(v.expiresAt)}.`;
      pending = { pkg, req, mine, expires: String(v.expiresAt) };
      $('off-recv-accept').hidden = false;
    } catch (err) { out.textContent = `Not accepted: ${err.message}`; }
  };

  $('off-recv-accept').onclick = () => {
    if (!pending) return;
    const { pkg, req, mine, expires } = pending;
    const frames = pkg.hops.map((h) => h.frame);
    const commitment = noteCommitment(req.note);
    queue.add({ frame: frames[frames.length - 1], before: frames.slice(0, -1), role: 'received', amount: req.note.amount, expires, commitment });
    const s = load();
    s.coins = [...(s.coins || []), {
      commitment,
      note: req.note,
      lock: { owner: identity.accountHex, witness: req.witness, expires_at_epoch: Number(expires), nullifier: mine.nullifier },
      origin: { proofs: pkg.proofs, hops: pkg.hops },
    }];
    s.requests = (s.requests || []).filter((r) => r.nullifier !== req.nullifier);
    save(s); pending = null;
    $('off-recv-accept').hidden = true; $('off-recv-pkg').value = '';
    render();
    ctx.note('Received and queued. It settles when this wallet (or anyone) syncs.');
  };

  $('off-pay').onclick = async () => {
    const s = load();
    try {
      if (!s.witness?.urls?.length) throw new Error('Set the witness and its addresses first.');
      let req;
      try { req = JSON.parse($('off-pay-request').value.trim()); } catch { throw new Error('That is not a payment request.'); }
      checkRequest(req, { chain: config.chain, zecAsset: config.zecAsset, witness: s.witness.id });
      const coins = (s.coins || []).filter((c) => (c.proof || c.origin) && !c.pending);
      const paid = await payOffline({
        chain: config.chain, identity, ownViewing, coins, request: req, witnessUrls: s.witness.urls, labels, wadText: ctx.wadText, synced: roots(),
        review: (card) => ask({ ...card, warn: '' }),
      });
      const { frame, pkg, body, picked, validUntil } = paid;
      const change = body.outputs[1];
      queue.add({
        frame, before: pkg.hops.slice(0, -1).map((h) => h.frame), role: 'sent', amount: req.note.amount, expires: String(validUntil),
        restore: picked, change: change ? noteCommitment(change.note) : undefined,
      });
      const now = load();
      now.coins = (now.coins || []).filter((c) => !picked.some((p) => p.commitment === c.commitment || p.note.nonce === c.note.nonce));
      if (change) {
        now.coins.push({ commitment: noteCommitment(change.note), note: change.note, lock: { owner: identity.accountHex, witness: req.witness, expires_at_epoch: Number(validUntil), nullifier: change.nullifier }, origin: { proofs: pkg.proofs, hops: pkg.hops } });
      }
      save(now);
      $('off-pay-out').value = JSON.stringify(pkg); $('off-pay-out').hidden = false; $('off-pay-copy').hidden = false;
      render();
      ctx.note(`Paid ${ctx.wadText(BigInt(req.note.amount))} ZEC offline, countersigned by the witness. Hand over the payment; it is final once synced, before epoch ${validUntil}.`);
    } catch (err) { ctx.note(err.message, true); }
  };
  $('off-pay-copy').onclick = () => ctx.copy($('off-pay-out').value, 'Payment copied.');

  render();
  return { render, lockedCommitments: () => new Set((load().coins || []).map((c) => c.commitment).filter(Boolean)) };
}
