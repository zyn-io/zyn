// The view page's link. Everything after `#` stays out of server logs.
//
// `view.html#<id>` for a lock. A grant adds the releases it was set up for
// (`n`), so a partly funded grant can say so, and a stoppable one the first 8
// hex of its stop key's account (`payer`), so a wrong key is refused before
// anything is signed or sent. `payer` is the grant's own hidden account, not
// the grantor's wallet.

const HEX32 = /^[0-9a-f]{64}$/;

export function viewLink(id, { planned, payer } = {}) {
  let f = id;
  if (planned != null) f += `&n=${planned}`;
  if (payer) f += `&payer=${payer.slice(0, 8)}`;
  return `view.html#${f}`;
}

/// `{ id, planned, payer }` from a fragment (with or without `#`); null if it names no schedule.
export function readLink(fragment) {
  const [id, ...rest] = String(fragment).replace(/^#/, '').split('&');
  if (!HEX32.test(id)) return null;
  const q = new URLSearchParams(rest.join('&'));
  const n = q.get('n');
  const payer = q.get('payer');
  return {
    id,
    planned: n && /^[1-9][0-9]{0,4}$/.test(n) ? Number(n) : null,
    payer: payer && /^[0-9a-f]{8}$/.test(payer) ? payer : null,
  };
}
