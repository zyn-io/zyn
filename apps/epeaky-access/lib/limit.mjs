// Requests per address per minute, for the endpoints that go on to a Solana
// node, Jupiter or the den. Counted in D1 (one round trip): Pages Functions
// have no rate-limit binding, and a count per isolate would not hold.

export const LIMITS = { claim: 40, move: 10, swap: 20, quote: 60 };

/// What one client is counted as: an IPv4 address, or an IPv6 /64 (one
/// network hands out the whole /64, so single addresses would not hold).
export function address(ip) {
  if (typeof ip !== 'string') return 'none';
  const v4 = ip.replace(/^::ffff:/i, '');
  if (/^\d{1,3}(\.\d{1,3}){3}$/.test(v4)) return v4;
  if (!/^[0-9a-f:]+$/i.test(ip) || ip.split('::').length > 2) return 'none';
  const [head, tail = null] = ip.split('::');
  const a = head ? head.split(':') : [];
  const b = tail ? tail.split(':') : [];
  const groups = tail === null ? a : [...a, ...Array(Math.max(0, 8 - a.length - b.length)).fill('0'), ...b];
  if (groups.length !== 8 || groups.some((g) => g.length < 1 || g.length > 4)) return 'none';
  return `${groups.slice(0, 4).map((g) => parseInt(g, 16).toString(16)).join(':')}::/64`;
}

/// Counts this request; true when the address is over the endpoint's limit.
export async function over(db, ip, what, now = Date.now()) {
  const minute = Math.floor(now / 60_000);
  const row = await db
    .prepare('INSERT INTO hits (k, n, until) VALUES (?, 1, ?) ON CONFLICT (k) DO UPDATE SET n = n + 1 RETURNING n')
    .bind(`${what}|${address(ip)}|${minute}`, (minute + 1) * 60_000)
    .first();
  return row.n > LIMITS[what];
}

/// Drops the minutes that are over.
export const sweep = (db, now = Date.now()) => db.prepare('DELETE FROM hits WHERE until <= ?').bind(now).run();
