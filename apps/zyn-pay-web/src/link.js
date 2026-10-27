// The view page's link: `view.html#<id>` for a lock or a grant. The id stays
// in the fragment, out of server logs. The node's row says the rest (payer,
// planned releases), so nothing a link carries can change what the page says.

const HEX32 = /^[0-9a-f]{64}$/;

export const viewLink = (id) => `view.html#${id}`;

/// `{ id }` from a fragment (with or without `#`); null if it names no schedule.
/// Anything after the id (old grant links carried `&n=` and `&payer=`) is ignored.
export function readLink(fragment) {
  const id = String(fragment).replace(/^#/, '').split('&')[0];
  return HEX32.test(id) ? { id } : null;
}
