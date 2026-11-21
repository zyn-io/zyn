// Notebook pages: a small Markdown parser and a DOM renderer.
// Pages are shared with other people, so nothing here builds HTML text:
// render uses createElement and textContent only, and the one attribute
// taken from page text is a link's href, after a protocol check.

const FENCE = /^\s{0,3}```\s*([^\s`]*)/;
const HEADING = /^\s{0,3}(#{1,6})\s+(.*?)\s*#*\s*$/;
const RULE = /^\s{0,3}([-*_])(?:\s*\1){2,}\s*$/;
const ITEM = /^\s*([-*]|\d+[.)])\s+(.*)$/;
const BOX = /^\[([ xX])\](?:\s+(.*)|$)/;
const QUOTE = /^\s{0,3}>\s?/;
const SEPARATOR = /^\s*\|?\s*:?-+:?\s*(?:\|\s*:?-+:?\s*)*\|?\s*$/;

// Only these protocols may become links.
const SAFE_PROTOCOLS = ['http:', 'https:', 'mailto:'];
function safeHref(href) {
  try {
    return SAFE_PROTOCOLS.includes(new URL(href).protocol) ? href : null;
  } catch {
    return null;
  }
}

// Inline: `code`, [[Page]], [text](url), **bold**, *italic*, _italic_.
function inline(s) {
  const out = [];
  let buf = '';
  const flush = () => {
    if (buf) out.push(buf);
    buf = '';
  };
  let i = 0;
  while (i < s.length) {
    const rest = s.slice(i);
    let m;
    if ((m = /^`([^`]+)`/.exec(rest))) {
      flush();
      out.push({ t: 'code', text: m[1] });
    } else if ((m = /^\[\[([^\[\]]+)\]\]/.exec(rest))) {
      flush();
      out.push({ t: 'page', title: m[1].trim() });
    } else if ((m = /^\[([^\[\]]*)\]\(([^()\s]*(?:\([^()\s]*\)[^()\s]*)*)\)/.exec(rest))) {
      flush();
      const href = safeHref(m[2]);
      const kids = inline(m[1]);
      if (href) out.push({ t: 'a', href, kids });
      else out.push(...kids); // an unsafe link keeps its words, not its target
    } else if ((m = /^\*\*(?=\S)(.+?)\*\*/.exec(rest))) {
      flush();
      out.push({ t: 'b', kids: inline(m[1]) });
    } else if ((m = /^\*(?=[^\s*])([^*]+?)\*/.exec(rest))) {
      flush();
      out.push({ t: 'i', kids: inline(m[1]) });
    } else if ((m = /^_(?=[^\s_])([^_]+?)_(?!\w)/.exec(rest)) && !/\w/.test(s[i - 1] || '')) {
      flush();
      out.push({ t: 'i', kids: inline(m[1]) });
    } else {
      buf += s[i];
      i++;
      continue;
    }
    i += m[0].length;
  }
  flush();
  return out;
}

function cells(line) {
  let t = line.trim();
  if (t.startsWith('|')) t = t.slice(1);
  if (t.endsWith('|') && !t.endsWith('\\|')) t = t.slice(0, -1);
  return t.split(/(?<!\\)\|/).map((c) => inline(c.replace(/\\\|/g, '|').trim()));
}

const isTableStart = (lines, i) => lines[i].includes('|') && i + 1 < lines.length && lines[i + 1].includes('|') && SEPARATOR.test(lines[i + 1]);

export function parse(text) {
  const lines = String(text).replace(/\r\n?/g, '\n').split('\n');
  const blocks = [];
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    let m;
    if (!line.trim()) {
      i++;
    } else if ((m = FENCE.exec(line))) {
      const body = [];
      i++;
      while (i < lines.length && !/^\s{0,3}```/.test(lines[i])) body.push(lines[i++]);
      i++; // the closing fence; an unclosed one runs to the end
      blocks.push({ t: 'code', lang: m[1], text: body.join('\n') });
    } else if ((m = HEADING.exec(line))) {
      blocks.push({ t: 'h', level: m[1].length, kids: inline(m[2]) });
      i++;
    } else if (RULE.test(line)) {
      blocks.push({ t: 'hr' });
      i++;
    } else if (QUOTE.test(line)) {
      const inner = [];
      while (i < lines.length && QUOTE.test(lines[i])) inner.push(lines[i++].replace(QUOTE, ''));
      blocks.push({ t: 'quote', blocks: parse(inner.join('\n')) });
    } else if (ITEM.test(line)) {
      const ordered = /^\s*\d/.test(line);
      const items = [];
      while (i < lines.length && ITEM.test(lines[i]) && !RULE.test(lines[i]) && /^\s*\d/.test(lines[i]) === ordered) {
        const [, marker, body] = ITEM.exec(lines[i]);
        const box = !ordered && BOX.exec(body);
        items.push(box ? { check: box[1] !== ' ', kids: inline(box[2] || '') } : { check: null, kids: inline(body) });
        i++;
      }
      blocks.push({ t: 'list', ordered, items });
    } else if (isTableStart(lines, i)) {
      const head = cells(line);
      const rows = [];
      i += 2;
      while (i < lines.length && lines[i].trim() && lines[i].includes('|')) rows.push(cells(lines[i++]));
      blocks.push({ t: 'table', head, rows });
    } else {
      const para = [];
      while (i < lines.length && lines[i].trim() && !(para.length && startsBlock(lines, i))) para.push(lines[i++].trim());
      blocks.push({ t: 'p', kids: inline(para.join(' ')) });
    }
  }
  return blocks;
}

// A line that ends a paragraph because a different block starts on it.
function startsBlock(lines, i) {
  const l = lines[i];
  return FENCE.test(l) || HEADING.test(l) || RULE.test(l) || QUOTE.test(l) || ITEM.test(l) || isTableStart(lines, i);
}

// Every checklist box in the page text, in order, skipping fenced code (also
// inside quotes): { line, at (the index of its mark in that line), done, text }.
// toggleCheck and checks both number boxes from this one list.
function boxes(lines) {
  const out = [];
  let fenced = false;
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i].replace(/\r$/, '');
    let body = line;
    while (QUOTE.test(body)) body = body.replace(QUOTE, '');
    if (/^\s{0,3}```/.test(body)) {
      fenced = !fenced;
      continue;
    }
    if (fenced) continue;
    const m = /^(\s*[-*]\s+\[)([ xX])(\](?:\s|$))/.exec(body);
    if (!m) continue;
    const at = line.length - body.length + m[1].length;
    out.push({ line: i, at, done: m[2] !== ' ', text: body.slice(m[0].length).trim() });
  }
  return out;
}

// Flip the n-th checklist box in the page text, skipping fenced code.
export function toggleCheck(text, n) {
  const lines = String(text).split('\n');
  const box = boxes(lines)[n];
  if (box) {
    const l = lines[box.line];
    lines[box.line] = l.slice(0, box.at) + (box.done ? ' ' : 'x') + l.slice(box.at + 1);
  }
  return lines.join('\n');
}

// The page's checklist items, numbered as toggleCheck counts them.
export function checks(text) {
  return boxes(String(text).split('\n')).map((b, n) => ({ n, done: b.done, text: b.text }));
}

// Draw blocks into a fragment. openPage(title) is called when a [[Page]] is clicked.
// Each checkbox carries data-n, its index across the whole page, for toggleCheck.
export function render(blocks, doc, openPage) {
  let box = 0;
  const el = (tag, cls) => {
    const e = doc.createElement(tag);
    if (cls) e.className = cls;
    return e;
  };

  function drawInline(kids, parent) {
    for (const k of kids) {
      if (typeof k === 'string') {
        parent.appendChild(doc.createTextNode(k));
      } else if (k.t === 'code') {
        const e = el('code');
        e.textContent = k.text;
        parent.appendChild(e);
      } else if (k.t === 'page') {
        const e = el('button', 'md-page');
        e.type = 'button';
        e.textContent = k.title;
        e.addEventListener('click', () => openPage(k.title));
        parent.appendChild(e);
      } else if (k.t === 'a') {
        const e = el('a');
        e.setAttribute('href', k.href);
        e.setAttribute('rel', 'noopener noreferrer');
        e.setAttribute('target', '_blank');
        drawInline(k.kids, e);
        parent.appendChild(e);
      } else {
        const e = el(k.t === 'b' ? 'strong' : 'em');
        drawInline(k.kids, e);
        parent.appendChild(e);
      }
    }
  }

  function draw(list, parent) {
    for (const b of list) {
      if (b.t === 'h') {
        const e = el('h' + b.level);
        drawInline(b.kids, e);
        parent.appendChild(e);
      } else if (b.t === 'p') {
        const e = el('p');
        drawInline(b.kids, e);
        parent.appendChild(e);
      } else if (b.t === 'list') {
        const e = el(b.ordered ? 'ol' : 'ul');
        for (const item of b.items) {
          const li = el('li', item.check === null ? '' : 'md-check');
          if (item.check !== null) {
            const c = el('input');
            c.type = 'checkbox';
            c.checked = item.check;
            c.dataset.n = String(box++);
            li.appendChild(c);
            li.appendChild(doc.createTextNode(' '));
          }
          drawInline(item.kids, li);
          e.appendChild(li);
        }
        parent.appendChild(e);
      } else if (b.t === 'quote') {
        const e = el('blockquote');
        draw(b.blocks, e);
        parent.appendChild(e);
      } else if (b.t === 'code') {
        const pre = el('pre');
        const code = el('code');
        code.textContent = b.text;
        pre.appendChild(code);
        parent.appendChild(pre);
      } else if (b.t === 'table') {
        const table = el('table');
        const thead = el('thead');
        const hr = el('tr');
        for (const c of b.head) {
          const th = el('th');
          drawInline(c, th);
          hr.appendChild(th);
        }
        thead.appendChild(hr);
        table.appendChild(thead);
        const tbody = el('tbody');
        for (const row of b.rows) {
          const tr = el('tr');
          for (const c of row) {
            const td = el('td');
            drawInline(c, td);
            tr.appendChild(td);
          }
          tbody.appendChild(tr);
        }
        table.appendChild(tbody);
        parent.appendChild(table);
      } else if (b.t === 'hr') {
        parent.appendChild(el('hr'));
      }
    }
  }

  const frag = doc.createDocumentFragment();
  draw(blocks, frag);
  return frag;
}
