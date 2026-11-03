// The notebook as a folder of Markdown files, and as a zip. Plain ES module,
// no imports: layout() and zip() are pure; LiveFolder keeps a chosen folder
// up to date through the File System Access API.

const enc = new TextEncoder();
const dec = new TextDecoder();

const MAX_NAME = 120;
const RESERVED = /^(con|prn|aux|nul|com[1-9]|lpt[1-9])$/i;

// One safe file or folder name: no separators or characters Windows refuses,
// no dots or spaces at the ends, at most MAX_NAME characters.
export function clean(s, fallback) {
  let t = String(s ?? '').replace(/[\u0000-\u001f\u007f\\/:*?"<>|]/g, '_').trim();
  t = t.replace(/^[.\s]+|[.\s]+$/g, '');
  if (!t) t = fallback;
  if (RESERVED.test(t)) t = `_${t}`;
  return t;
}

const clip = (s, n) => Array.from(s).slice(0, n).join('');

// Siblings share a Set of names already taken (compared in lower case, since
// most disks do not tell "A" from "a"). A repeat gets " (2)", " (3)", ...
export function unique(taken, base, ext) {
  for (let n = 1; ; n++) {
    const suffix = n === 1 ? '' : ` (${n})`;
    const name = clip(base, MAX_NAME - suffix.length).replace(/[.\s]+$/, '') + suffix;
    const key = (name + ext).toLowerCase();
    if (!taken.has(key)) { taken.add(key); return name + ext; }
  }
}

const byOrder = (a, b) => (a.order - b.order) || (a.title ?? a.name ?? '').localeCompare(b.title ?? b.name ?? '') || (a.id < b.id ? -1 : 1);

function front(id, page) {
  if (!/^[0-9a-f]{64}$/.test(id)) throw new Error('A page id is not 64 hex characters.');
  // Each tag is a JSON string, so a newline or quote cannot leave its line.
  const tags = (page.tags || []).map((t) => JSON.stringify(String(t))).join(', ');
  return `---\nid: ${id}\ntags: [${tags}]\nupdated: ${new Date(page.at).toISOString()}\n---\n\n${page.text ?? ''}`;
}

// index + Map id → Page become Map path → file text. Binned pages are left out.
export function layout(index, pages) {
  const out = new Map();
  const shelves = Object.entries(index.shelves || {}).map(([id, s]) => ({ id, ...s }));
  const entries = Object.entries(index.pages || {}).filter(([, e]) => e.binned == null).map(([id, e]) => ({ id, ...e }));
  const known = new Set(shelves.map((s) => s.id));
  const place = (parent) => (parent && known.has(parent) ? parent : null);
  const dirOf = new Map(); // shelf id → path prefix
  // One name set per directory, shared by its shelves and its pages.
  const takenIn = new Map();
  const names = (prefix) => { if (!takenIn.has(prefix)) takenIn.set(prefix, new Set()); return takenIn.get(prefix); };
  const walk = (parent, prefix) => {
    const taken = names(prefix);
    for (const s of shelves.filter((x) => place(x.parent) === parent).sort(byOrder)) {
      const p = prefix + unique(taken, clean(s.name, 'Untitled'), '');
      dirOf.set(s.id, `${p}/`);
      walk(s.id, `${p}/`);
    }
  };
  walk(null, '');
  for (const e of entries.sort(byOrder)) {
    const page = pages.get(e.id);
    const prefix = dirOf.get(place(e.shelf)) ?? '';
    const title = page?.title ?? e.title;
    out.set(prefix + unique(names(prefix), clean(title, 'Untitled'), '.md'), front(e.id, { ...page, text: page?.text ?? '', tags: page?.tags ?? e.tags ?? [], at: page?.at ?? e.at ?? 0 }));
  }
  return out;
}

// CRC-32 (the zip and PNG polynomial).
const CRC = (() => {
  const t = new Uint32Array(256);
  for (let n = 0; n < 256; n++) { let c = n; for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1; t[n] = c >>> 0; }
  return t;
})();
function crc32(u8) {
  let c = 0xffffffff;
  for (let i = 0; i < u8.length; i++) c = CRC[(c ^ u8[i]) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

// A zip with every file stored as it is. Names are UTF-8 (bit 11).
export function zip(files) {
  const DOS_TIME = 0;
  const DOS_DATE = ((2026 - 1980) << 9) | (1 << 5) | 1;
  const parts = []; const central = [];
  let offset = 0; let total = 0;
  for (const [path, data] of files) {
    const name = enc.encode(path);
    const body = typeof data === 'string' ? enc.encode(data) : data;
    total += body.length + name.length * 2 + 76;
    if (total >= 0xffffffff || files.size >= 0xffff) throw new Error('The notebook is too large to export as one zip.');
    const crc = crc32(body);
    const lh = new DataView(new ArrayBuffer(30));
    lh.setUint32(0, 0x04034b50, true); lh.setUint16(4, 20, true); lh.setUint16(6, 0x0800, true);
    lh.setUint16(10, DOS_TIME, true); lh.setUint16(12, DOS_DATE, true);
    lh.setUint32(14, crc, true); lh.setUint32(18, body.length, true); lh.setUint32(22, body.length, true);
    lh.setUint16(26, name.length, true);
    const ch = new DataView(new ArrayBuffer(46));
    ch.setUint32(0, 0x02014b50, true); ch.setUint16(4, 20, true); ch.setUint16(6, 20, true); ch.setUint16(8, 0x0800, true);
    ch.setUint16(12, DOS_TIME, true); ch.setUint16(14, DOS_DATE, true);
    ch.setUint32(16, crc, true); ch.setUint32(20, body.length, true); ch.setUint32(24, body.length, true);
    ch.setUint16(28, name.length, true); ch.setUint32(42, offset, true);
    parts.push(new Uint8Array(lh.buffer), name, body);
    central.push(new Uint8Array(ch.buffer), name);
    offset += 30 + name.length + body.length;
  }
  const cdSize = central.reduce((n, p) => n + p.length, 0);
  const end = new DataView(new ArrayBuffer(22));
  end.setUint32(0, 0x06054b50, true); end.setUint16(8, files.size, true); end.setUint16(10, files.size, true);
  end.setUint32(12, cdSize, true); end.setUint32(16, offset, true);
  const all = [...parts, ...central, new Uint8Array(end.buffer)];
  const out = new Uint8Array(all.reduce((n, p) => n + p.length, 0));
  let o = 0;
  for (const p of all) { out.set(p, o); o += p.length; }
  return out;
}

const sha = async (u8) => [...new Uint8Array(await globalThis.crypto.subtle.digest('SHA-256', u8))].map((x) => x.toString(16).padStart(2, '0')).join('');
const bytesOf = (d) => (typeof d === 'string' ? enc.encode(d) : d);

// A chosen folder on this device, kept in step with the notebook. The handle
// is in kv (nb:folder); what we wrote, as path → SHA-256, in nb:folder:written.
// Nothing here ever deletes a directory, or a file that no longer has the
// content we wrote.
export class LiveFolder {
  constructor(kv) { this.kv = kv; }

  async connect() {
    const h = await globalThis.showDirectoryPicker({ mode: 'readwrite' });
    await this.kv.put('nb:folder', h);
    await this.kv.put('nb:folder:written', {});
  }

  async state() {
    const h = await this.kv.get('nb:folder');
    if (!h) return 'none';
    if (typeof h.queryPermission !== 'function') return 'ok';
    const p = await h.queryPermission({ mode: 'readwrite' });
    return p === 'granted' ? 'ok' : 'reconnect';
  }

  // From a user gesture only.
  async resume() {
    const h = await this.kv.get('nb:folder');
    if (!h) return false;
    if (typeof h.requestPermission !== 'function') return true;
    return (await h.requestPermission({ mode: 'readwrite' })) === 'granted';
  }

  async #dirFor(root, path, create) {
    const segs = path.split('/');
    const file = segs.pop();
    let d = root;
    for (const s of segs) d = await d.getDirectoryHandle(s, { create });
    return { d, file };
  }

  async #read(root, path) {
    try {
      const { d, file } = await this.#dirFor(root, path, false);
      return new Uint8Array(await (await (await d.getFileHandle(file)).getFile()).arrayBuffer());
    } catch { return null; }
  }

  // A name beside `path` that nothing holds yet: "Plan (edited in folder).md", then "... 2).md".
  async #sibling(root, path, taken) {
    const stem = path.replace(/\.md$/, '');
    for (let n = 1; ; n++) {
      const cand = `${stem} (edited in folder${n === 1 ? '' : ` ${n}`}).md`;
      if (taken.has(cand.toLowerCase())) continue;
      if ((await this.#read(root, cand)) === null) { taken.add(cand.toLowerCase()); return cand; }
    }
  }

  async write(files) {
    const root = await this.kv.get('nb:folder');
    if (!root) throw new Error('No folder is connected.');
    const written = { ...((await this.kv.get('nb:folder:written')) || {}) };
    const next = {};
    // What we wrote at a path, matching names the way the disk may.
    const wroteAt = (path) => written[path] ?? Object.entries(written).find(([k]) => k.toLowerCase() === path.toLowerCase())?.[1];
    const taken = new Set([...files.keys()].map((p) => p.toLowerCase()));
    for (const [path, data] of files) {
      const body = bytesOf(data);
      const h = await sha(body);
      next[path] = h;
      if (written[path] === h) continue;
      // Something else already sits here (edited by hand, or there before us):
      // keep its content beside it before ours goes in.
      const there = await this.#read(root, path);
      if (there !== null) {
        const hh = await sha(there);
        if (hh === h) continue;
        const mine = wroteAt(path);
        if (mine === undefined || hh !== mine) {
          const copy = await this.#sibling(root, path, taken);
          const c = await this.#dirFor(root, copy, true);
          const cw = await (await c.d.getFileHandle(c.file, { create: true })).createWritable();
          await cw.write(there);
          await cw.close();
        }
      }
      const { d, file } = await this.#dirFor(root, path, true);
      const w = await (await d.getFileHandle(file, { create: true })).createWritable();
      await w.write(body);
      await w.close();
    }
    // On a disk that ignores case, "Plan.md" and "plan.md" are one file: never
    // remove an old path that a new one now names.
    const keep = new Set(Object.keys(next).map((p) => p.toLowerCase()));
    for (const [path, h] of Object.entries(written)) {
      if (path in next || keep.has(path.toLowerCase())) continue;
      const buf = await this.#read(root, path);
      if (buf === null || (await sha(buf)) !== h) continue;
      try {
        const { d, file } = await this.#dirFor(root, path, false);
        await d.removeEntry(file);
      } catch { /* already gone */ }
    }
    await this.kv.put('nb:folder:written', next);
  }
}
