// The Offline payments view: lock, pay, receive, and the queue.
//
// Offline payments are final only once synced, and until then the named
// witness is what stops a double spend. Both are said inline, on the view,
// where a holder decides — not behind a tip.

import QRCode from 'qrcode';
import { x25519 } from '@noble/curves/ed25519.js';
import { hex, nullifierOf, unhex } from './object.js';
import {
  MARGIN, offlineKey, askWitnesses, buildBody, fetchLockProof, lockIntent, noteCommitment, offlineQueue, openReceived,
  paymentRequest, signPayment, signedRequest, syncQueue, syncRoots, verifyPackage,
} from './offline.js';

const EPOCHS_PER_DAY = 8_640n;
const esc = (s) => String(s).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const short = (s) => `${String(s).slice(0, 8)}…${String(s).slice(-6)}`;

export function offlineSection() {
  return `<section class="activity offline">
    <div class="section-title"><h2>Offline payments</h2><span id="off-status">—</span></div>
    <p class="notice show" id="off-risk">Payments made or received offline are final only once synced. Until then, the witness named here is what stops a note being paid twice. Sync before the epoch shown on each payment.</p>
    <div class="account-card"><div>
      <span>Witness</span><code id="off-witness">None set</code>
      <p class="muted" id="off-bond"></p>
      <label class="visually-hidden" for="off-witness-id">Witness ID</label><input id="off-witness-id" class="withdraw-input" autocomplete="off" spellcheck="false" placeholder="Witness ID (64 hex)">
      <label class="visually-hidden" for="off-witness-urls">Witness addresses</label><input id="off-witness-urls" class="withdraw-input" autocomplete="off" spellcheck="false" placeholder="Witness addresses, comma-separated (http://…)">
      <button class="quiet" id="off-witness-save">Save witness</button>
    </div></div>
    <form class="account-card" id="off-lock"><div>
      <span>Lock ZEC for offline use</span>
      <label class="visually-hidden" for="off-lock-amount">Amount</label><input id="off-lock-amount" class="withdraw-input" inputmode="decimal" autocomplete="off" placeholder="0.0 ZEC">
      <label>Until <select id="off-lock-days"><option value="1">1 day</option><option value="3">3 days</option><option value="7" selected>7 days</option><option value="14">14 days</option></select></label>
      <p class="muted">Locked notes move only through the witness until the lock ends; then you can unlock them yourself.</p>
    </div><div><button class="primary" type="submit">Lock <span>→</span></button></div></form>
    <div class="account-card"><div><span>Locked</span><b id="off-locked">—</b><p class="muted" id="off-locked-note"></p></div><div><button class="quiet" id="off-sync">Sync</button></div></div>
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

/// `ctx`: config, identity, root, note(text, bad), freshHeld(), submitIntent(bytes),
/// parseAmount(text) → WAD bigint, wadText(wad), storage.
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
  let pending = null;

  const render = () => {
    const s = load();
    const w = s.witness;
    $('off-witness').textContent = w ? `${short(w.id)}${w.urls?.length ? ` · ${w.urls.length} address${w.urls.length > 1 ? 'es' : ''}` : ''}` : 'None set';
    const bond = (s.coins || []).find((c) => c.proof)?.proof?.bond;
    $('off-bond').textContent = bond ? `Bond ${ctx.wadText(BigInt(bond.remaining))} ZEC until epoch ${bond.until_epoch}; ${bond.threshold} of ${bond.keys.length} keys must sign.` : '';
    const coins = (s.coins || []).filter((c) => !w || c.lock.witness === w.id);
    const total = coins.reduce((t, c) => t + BigInt(c.note.amount), 0n);
    $('off-locked').textContent = `${ctx.wadText(total)} ZEC`;
    const soonest = coins.reduce((m, c) => (m === null || c.lock.expires_at_epoch < m ? c.lock.expires_at_epoch : m), null);
    const unproven = coins.filter((c) => !c.proof && !c.origin).length;
    $('off-locked-note').textContent = coins.length
      ? `${coins.length} note${coins.length > 1 ? 's' : ''}; the first lock ends at epoch ${soonest}.${unproven ? ` ${unproven} not ready offline yet: sync after the next snapshot (up to an hour).` : ''}`
      : 'Nothing locked.';
    const r = roots();
    $('off-status').textContent = r.roots.length ? `synced at epoch ${r.epoch}` : 'not synced';
    const q = queue.list();
    $('off-queue-count').textContent = String(q.filter((e) => e.state === 'queued').length);
    $('off-queue').innerHTML = q.length
      ? q.slice().reverse().map((e) => `<li><b>${e.role === 'sent' ? 'Paid' : 'Received'} ${esc(ctx.wadText(BigInt(e.amount || 0)))} ZEC</b><span>${e.state === 'queued' ? `Queued · sync before epoch ${esc(e.expires)}` : e.state === 'synced' ? 'Synced' : `Refused: ${esc(e.why || '')}`}</span></li>`).join('')
      : '<li class="muted">Nothing queued.</li>';
  };

  $('off-witness-save').onclick = () => {
    const id = $('off-witness-id').value.trim().toLowerCase();
    if (!/^[0-9a-f]{64}$/.test(id)) { ctx.note('A witness ID is 64 hex characters.', true); return; }
    const urls = $('off-witness-urls').value.split(',').map((u) => u.trim()).filter(Boolean);
    if (urls.some((u) => !/^https?:\/\//.test(u))) { ctx.note('Witness addresses start with http:// or https://.', true); return; }
    const s = load(); s.witness = { id, urls }; save(s); render();
    ctx.note('Witness saved.');
  };

  $('off-lock').onsubmit = async (e) => {
    e.preventDefault();
    const s = load();
    try {
      if (!s.witness) throw new Error('Set a witness first.');
      const want = ctx.parseAmount($('off-lock-amount').value.trim());
      const locked = new Set((s.coins || []).map((c) => c.commitment));
      const held = (await ctx.freshHeld()).filter((h) => h.asset === config.zecAsset && !locked.has(h.commitment) && h.nonce);
      const picked = [];
      let sum = 0n;
      for (const h of held.sort((a, b) => (a.amount < b.amount ? 1 : -1))) { if (sum >= want) break; picked.push(h); sum += h.amount; }
      if (sum < want) throw new Error('Not that much ZEC in apps.');
      const status = await ctx.status();
      const expiresAt = BigInt(status.epoch) + EPOCHS_PER_DAY * BigInt($('off-lock-days').value);
      const notes = picked.map((h) => ({ commitment: h.commitment, nullifier: hex(nullifierOf(identity.nullifier, unhex(h.commitment))) }));
      await ctx.submitIntent(lockIntent({ owner: identity.accountHex, witness: s.witness.id, expiresAt, notes }));
      s.coins = [...(s.coins || []), ...picked.map((h, i) => ({
        commitment: h.commitment,
        note: { asset: h.asset, amount: h.amount.toString(), owner: identity.accountHex, nonce: h.nonce },
        lock: { owner: identity.accountHex, witness: s.witness.id, expires_at_epoch: Number(expiresAt), nullifier: notes[i].nullifier },
      }))];
      save(s); render();
      ctx.note(`Locked ${ctx.wadText(sum)} ZEC until epoch ${expiresAt}. Ready for offline use after the next snapshot; sync then.`);
    } catch (err) { ctx.note(err.message, true); }
  };

  $('off-sync').onclick = async () => {
    try {
      const r = await syncRoots(config.rpcUrl, storage, rootsKey);
      if (!r.active) throw new Error('Offline payments are not active on this chain yet.');
      const s = load();
      for (const c of s.coins || []) {
        if (c.proof || c.origin) continue;
        try { c.proof = await fetchLockProof(config.rpcUrl, c.note); } catch { /* not under a snapshot yet */ }
      }
      save(s);
      const done = await syncQueue(queue, config.rpcUrl);
      const refused = done.filter((d) => d.state === 'refused').length;
      render();
      ctx.note(`Synced at epoch ${r.epoch}.${done.length ? ` ${done.filter((d) => d.state === 'synced').length} payment(s) settled${refused ? `, ${refused} refused` : ''}.` : ''}`, refused > 0);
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
      const r = roots();
      const v = await verifyPackage({ chain: config.chain, pkg, roots: r.roots, expected: { note: req.note, nullifier: req.nullifier }, now: BigInt(r.epoch), margin: MARGIN });
      if (!v.ok) throw new Error(v.why);
      const mine = last.body.outputs.find((o) => o.nullifier === req.nullifier);
      const opened = openReceived(mine, identity.viewing);
      if (!opened || opened.amount !== req.note.amount) throw new Error('The note sealed to you does not open to the amount asked.');
      out.textContent = `${ctx.wadText(BigInt(req.note.amount))} ZEC, not final until synced. Witness ${short(v.witness)} (${v.threshold} of ${v.keys} keys, bond ${ctx.wadText(BigInt(v.bond.remaining))} ZEC). Sync before epoch ${v.expiresAt}.`;
      pending = { pkg, req, mine, expires: String(v.expiresAt) };
      $('off-recv-accept').hidden = false;
    } catch (err) { out.textContent = `Not accepted: ${err.message}`; }
  };

  $('off-recv-accept').onclick = () => {
    if (!pending) return;
    const { pkg, req, mine, expires } = pending;
    const frames = pkg.hops.map((h) => h.frame);
    queue.add({ frame: frames[frames.length - 1], before: frames.slice(0, -1), role: 'received', amount: req.note.amount, expires });
    const s = load();
    s.coins = [...(s.coins || []), {
      commitment: noteCommitment(req.note),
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
      const req = JSON.parse($('off-pay-request').value.trim());
      if (req.v !== 1 || req.chain !== config.chain) throw new Error('That request is for another chain.');
      if (req.witness !== s.witness.id) throw new Error('That request names another witness.');
      const coins = (s.coins || []).filter((c) => c.proof || c.origin);
      const { body, picked } = buildBody({ identity, ownViewing, coins, request: req });
      const proofs = [];
      const hops = [];
      for (const c of picked) {
        if (c.proof) proofs.push({ proof: c.proof, note: c.note });
        for (const p of c.origin?.proofs || []) if (!proofs.some((x) => x.proof.commitment === p.proof.commitment)) proofs.push(p);
        for (const h of c.origin?.hops || []) if (!hops.some((x) => x.frame === h.frame)) hops.push(h);
      }
      const threshold = (proofs[0]?.proof?.bond?.threshold) || 1;
      const request = await signedRequest({ chain: config.chain, identity, proofs, hops, body });
      const cert = await askWitnesses(s.witness.urls, request, threshold);
      const validUntil = BigInt(Math.min(...picked.map((c) => c.lock.expires_at_epoch)));
      const frame = await signPayment({ chain: config.chain, identity, body, cert, validUntil });
      const pkg = { proofs, hops: [...hops, { body, cert, frame }] };
      queue.add({ frame, before: hops.map((h) => h.frame), role: 'sent', amount: req.note.amount, expires: String(validUntil) });
      const spent = new Set(picked);
      s.coins = (s.coins || []).filter((c) => !spent.has(c) && !picked.some((p) => p.note.nonce === c.note.nonce));
      const change = body.outputs[1];
      if (change) {
        s.coins.push({ commitment: noteCommitment(change.note), note: change.note, lock: { owner: identity.accountHex, witness: req.witness, expires_at_epoch: Number(validUntil), nullifier: change.nullifier }, origin: { proofs, hops: pkg.hops } });
      }
      save(s);
      $('off-pay-out').value = JSON.stringify(pkg); $('off-pay-out').hidden = false; $('off-pay-copy').hidden = false;
      render();
      ctx.note(`Paid ${ctx.wadText(BigInt(req.note.amount))} ZEC offline, countersigned by the witness. Hand over the payment; it is final once synced, before epoch ${validUntil}.`);
    } catch (err) { ctx.note(err.message, true); }
  };
  $('off-pay-copy').onclick = () => ctx.copy($('off-pay-out').value, 'Payment copied.');

  render();
  return { render, lockedCommitments: () => new Set((load().coins || []).map((c) => c.commitment).filter(Boolean)) };
}
