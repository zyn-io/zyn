// The Notebook in a real browser, its policy enforced: a page written, kept
// through a reload at once, put on a shelf and tagged; sealed on the den; on a
// linked device and on a fresh one through its recovery key; the bin, versions,
// a live folder (OPFS standing in for a folder on disk) and the export; Delete
// account leaving it to a linked device, and taking it off the den where no
// other device has it; a second tab, read-only; and the phone layout. An
// agent of A's (epeaky-agent, ../agent/build.sh run first): its notebook in
// the switcher on A and A2, its Backlog, and "Remove as your agent".
//
//   (cd ../server && mix phx.server)       # the dev den on :4000, never :4200
//   ./build.sh ../server/priv/page          # its page
//   node tests/notebook.e2e.mjs            (CHROMIUM=… for another Chrome)
import { createRequire } from 'node:module';
import { execFileSync } from 'node:child_process';
import { readFileSync, writeFileSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

// playwright-core from this package (npm install), or from PLAYWRIGHT_FROM, a folder that has it.
const require = createRequire(process.env.PLAYWRIGHT_FROM ? `${process.env.PLAYWRIGHT_FROM.replace(/\/$/, '')}/package.json` : import.meta.url);
const { chromium } = require('playwright-core');
const DEN = process.env.DEN || 'http://localhost:4000';
const SHOTS = process.env.SHOTS || tmpdir();
const CHROME = process.env.CHROMIUM || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
const SERVER = new URL('../../server/', import.meta.url).pathname;

// What the host runs on the den's server, against its database.
const host = (expr) => execFileSync('mix', ['run', '--no-start', '-e', `${process.env.DEN_ENV ? `Code.eval_file(${JSON.stringify(process.env.DEN_ENV)}); ` : ''}Application.ensure_all_started(:ecto_sqlite3); {:ok, _} = Den.Repo.start_link(); ${expr}`], { cwd: SERVER, encoding: 'utf8' }).trim().split('\n').at(-1);
const invite = () => host('IO.puts(hd(Den.Gate.Members.invite(1, 1)))');
// The agent's command line, its state in a folder of its own: its output, or { err } when it fails.
const AGENT_HOME = mkdtempSync(join(tmpdir(), 'nb-agent-'));
const agentCli = (...args) => {
  try { return execFileSync(process.execPath, [new URL('../../agent/bin/epeaky-agent.mjs', import.meta.url).pathname, ...args, '--agent', 'scout'], { env: { ...process.env, EPEAKY_HOME: AGENT_HOME }, encoding: 'utf8', timeout: 90_000 }).trim(); } catch (e) { return { err: String(e.stderr || e.message).trim() }; }
};
async function eventually(f, ms = 30000) {
  const end = Date.now() + ms;
  while (Date.now() < end) { const v = await f(); if (v) return v; await new Promise((r) => setTimeout(r, 500)); }
  return null;
}

const pageConfig = new URL('../../server/priv/page/config.json', import.meta.url);
const savedConfig = readFileSync(pageConfig, 'utf8');
writeFileSync(pageConfig, JSON.stringify({ keysUrl: '/door/keys', prefix: 'nb-e2e' }));

const b = await chromium.launch({ executablePath: CHROME, headless: true });
const errs = [];
const csp = [];
const ok = (c, w) => { console.log(`${c ? 'PASS' : 'FAIL'}  ${w}`); if (!c) process.exitCode = 1; };
// Polled from here, not with waitForFunction: that returns at once when the
// condition is async (a Promise is truthy), so such a check would pass unseen.
async function until(p, f, arg, ms = 30000) {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    try { if (await p.evaluate(f, arg)) return true; } catch { /* navigating: try again */ }
    await new Promise((r) => setTimeout(r, 250));
  }
  return false;
}
async function person(name, url, phone = false) {
  const ctx = await b.newContext(phone ? { viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true } : { viewport: { width: 1300, height: 900 }, acceptDownloads: true });
  // A folder to keep: the origin's private file system stands in for one picked on disk.
  await ctx.addInitScript(() => { window.showDirectoryPicker = () => navigator.storage.getDirectory(); });
  const p = await ctx.newPage();
  p.on('pageerror', (e) => errs.push(`${name}: ${e.message.slice(0, 200)}`));
  p.on('console', (m) => { if (/Content Security Policy|Refused to/.test(m.text())) csp.push(`${name}: ${m.text().slice(0, 200)}`); });
  await p.goto(url, { waitUntil: 'networkidle' });
  return { ctx, p };
}
const inside = (p, ms = 20000) => p.waitForSelector('#den:not([hidden])', { timeout: ms }).then(() => true, () => false);
const shot = (p, n) => p.screenshot({ path: `${SHOTS}/notebook-e2e-${n}.png` });
// The ask dialog: its field filled, then its button.
async function answer(p, value) {
  await p.waitForSelector('#ask[open]');
  if (value !== undefined) await p.fill('#ask .ask-field input', value);
  await p.click('#ask [data-yes]');
}
const nb = (p, what) => p.locator(`#notebook [data-nb="${what}"]`).first();
const pageId = (p, title) => p.evaluate(([t]) => window.__den.notebook.pages().find((x) => x.title === t)?.id, [title]);
const textOf = (p, id) => p.evaluate(([i]) => window.__den.notebook.read(i).then((x) => x.text), [id]);
// A page's row by its whole title ("Plans", not "Plans (copy from this device)").
const row = (p, title) => p.locator('#notebook .nb-tree [data-page]').filter({ hasText: new RegExp(`^${title}$`) }).first();

const PLANS = ['# Trip', '```', '- [ ] not a box', '```', '- [ ] Book flights', '- [ ] Pack', '- [x] Visa', '', 'See [x](javascript:alert(1)) and [the map](https://example.org/map).'].join('\n');

try {
  // 1. A writes "Plans" with a checklist; the recovery prompt says what is at stake.
  const A = await person('A', `${DEN}/#invite=${invite()}`);
  ok(await inside(A.p), 'A is in through an invite link');
  await A.p.click('#notebook-go');
  ok(await A.p.isVisible('#notebook') && await nb(A.p, 'new-page').isVisible() && await nb(A.p, 'recover').isVisible(), '1. with no notebook: "New page" and "Open with a recovery key"');
  await nb(A.p, 'new-page').click();
  await answer(A.p, 'Plans');
  await A.p.waitForSelector('#notebook .nb-text');
  ok(await until(A.p, () => document.querySelector('#nb-key')?.open && /The den cannot read your notebook and cannot open it for you\. If you lose every device and have no recovery key, your notebook is gone\./.test(document.querySelector('#nb-key').textContent), null, 10000), '1. the first page made: the recovery prompt at once, with its disclosure inline');
  await A.p.click('#nb-key [data-nb="show-code"]');
  const code = await A.p.inputValue('#nb-key .nb-code');
  await shot(A.p, 'recovery');
  ok(/^[0-9A-Z]{5}(-[0-9A-Z]{5}){10}$/.test(code), `1. "Show the code" shows the recovery code (${code.slice(0, 11)}…)`);
  await A.p.click('#nb-key [data-close]');
  await A.p.fill('#notebook .nb-text', PLANS);
  await nb(A.p, 'edit').click();
  await A.p.waitForSelector('#notebook .nb-body');
  ok(!(await A.p.evaluate(() => document.querySelector('#nb-key').open)), '1. a key saved: "Done" does not ask again');
  const plans = await pageId(A.p, 'Plans');
  ok(await A.p.locator('#notebook .nb-body input[type="checkbox"]').count() === 3, '1. the page reads as Markdown: three boxes, the one in code is not one');
  ok(await A.p.locator('#notebook .nb-body a').count() === 1 && /example\.org/.test(await A.p.getAttribute('#notebook .nb-body a', 'href')), '1. a javascript: link renders no link; an https one does');
  // The box drawn beside "Pack" ticks "Pack" in the text: the boxes' numbers
  // and the text's boxes agree, the "[ ]" in code counting for neither.
  await A.p.locator('#notebook .nb-body li', { hasText: 'Pack' }).locator('input[type="checkbox"]').click();
  const ticked = PLANS.replace('- [ ] Pack', '- [x] Pack');
  ok(await until(A.p, ([i, want]) => window.__den.notebook.read(i).then((x) => x.text === want), [plans, ticked], 5000), '1. ticking the box beside "Pack" changes exactly "- [ ] Pack" in the text');
  const t1 = await textOf(A.p, plans);
  ok(t1.includes('- [x] Pack') && t1.includes('- [ ] Book flights') && t1.includes('- [x] Visa') && t1.includes('```\n- [ ] not a box\n```'), '1. Book flights stays open, Visa ticked, the line in code untouched');

  // 2. A line typed, then a reload at once: the line is there.
  await nb(A.p, 'edit').click();
  await A.p.focus('#notebook .nb-text');
  await A.p.press('#notebook .nb-text', 'Control+End');
  await A.p.keyboard.type('\nCall the hotel');
  await A.p.waitForTimeout(150);
  await A.p.reload({ waitUntil: 'networkidle' });
  ok(await inside(A.p), 'A is back after the reload');
  ok((await textOf(A.p, plans)).endsWith('Call the hotel'), '2. what was typed 150 ms before the reload is kept');
  await A.p.click('#notebook-go');
  await row(A.p, 'Plans').click();
  ok(await until(A.p, () => /Call the hotel/.test(document.querySelector('#notebook .nb-body')?.textContent || ''), null, 5000), '2. and the page shows it');

  // 3. A shelf "Work", "Plans" dragged onto it, tagged q4.
  await nb(A.p, 'new-shelf').click();
  await answer(A.p, 'Work');
  await A.p.waitForSelector('#notebook .nb-tree [data-shelf]');
  const work = await A.p.evaluate(() => window.__den.notebook.shelves().find((s) => s.name === 'Work')?.id);
  await row(A.p, 'Plans').dragTo(A.p.locator(`#notebook .nb-tree [data-shelf="${work}"] > .nb-shelf-row`));
  ok(await until(A.p, ([i, w]) => window.__den.notebook.pages().find((x) => x.id === i)?.shelf === w, [plans, work], 5000), '3. "Plans" dragged onto "Work" is on it');
  ok(await until(A.p, ([w]) => !!document.querySelector(`#notebook .nb-tree [data-shelf="${w}"] [data-page]`)?.textContent.includes('Plans'), [work], 5000), '3. the tree shows it under "Work"');
  await row(A.p, 'Plans').click();
  await nb(A.p, 'tags').click();
  await A.p.waitForSelector('#ask[open]');
  ok(await A.p.evaluate(() => { const t = document.querySelector('#ask .ask-text'); return t.textContent === 'Separated by commas.i' && t.querySelector('.tip') && !/every shelf/.test(t.textContent); }), '3. the Tags dialog explains tags behind an "i", not in its text');
  await A.p.click('#ask .ask-text .tip');
  ok(/A tag shows its pages from every shelf\./.test(await A.p.textContent('#ask .bubble')), '3. the "i" opens the explanation');
  await answer(A.p, 'q4');
  ok(await until(A.p, () => !!document.querySelector('#notebook .nb-tags [data-tag="q4"]'), null, 5000), '3. the tag q4 shows as a chip');
  await A.p.click('#notebook .nb-tags [data-tag="q4"]');
  ok(await until(A.p, () => [...document.querySelectorAll('#notebook .nb-tree [data-page]')].map((x) => x.textContent).join('|').includes('Plans'), null, 5000), '3. the chip shows "Plans"');
  await shot(A.p, 'desktop');
  await A.p.click('#notebook .nb-tags [data-tag="q4"]');

  // 4. Sealed on the den.
  await A.p.evaluate(() => window.__den.notebook.flush());
  ok(await until(A.p, () => window.__den.notebook.unsent() === 0, null, 10000) && /Saved/.test(await A.p.textContent('#notebook .nb-status')), '4. everything is on the den, and the status says "Saved"');
  ok(host('IO.puts(Den.Notes.total() > 0)') === 'true', '4. the den holds notebook bytes');
  ok(host('import Ecto.Query; IO.puts(Enum.any?(Den.Repo.all(from v in "note_versions", select: v.bytes), &(String.contains?(&1, "Plans") or String.contains?(&1, "Book flights") or String.contains?(&1, "Work"))))') === 'false', '4. no version on the den holds "Plans", "Book flights" or "Work" in the clear');

  // 5. A2, linked to A with the link code: the same notebook.
  const A2 = await person('A2', `${DEN}/#invite=${invite()}`);
  ok(await inside(A2.p) && await until(A2.p, () => window.__den.inRoom('general'), null, 30000) && await until(A.p, () => window.__den.inRoom('general'), null, 30000), 'A2 is in General');
  const a2Key = await A2.p.evaluate(() => window.__den.me.key);
  await until(A.p, ([k]) => window.__den.members('general').some((m) => m.key === k), [a2Key], 20000);
  await A.p.click('#link-device');
  await A.p.waitForSelector('#ask[open]');
  const linkCode = /type (\S+) within/.exec(await A.p.textContent('#ask .ask-text'))?.[1];
  await A.p.click('#ask [data-yes]');
  await A2.p.click('#link-code');
  await answer(A2.p, linkCode);
  ok(await until(A2.p, () => window.__den.notebook.pages().some((x) => x.title === 'Plans'), null, 30000), '5. the linked device holds the notebook');
  await A2.p.click('#notebook-go');
  ok(await until(A2.p, ([w]) => [...document.querySelectorAll(`#notebook .nb-tree [data-shelf="${w}"] [data-page]`)].some((x) => x.textContent === 'Plans'), [work], 10000), '5. its Notebook shows "Plans" on "Work"');
  await row(A2.p, 'Plans').click();
  ok(await until(A2.p, () => /Book flights/.test(document.querySelector('#notebook .nb-body')?.textContent || ''), null, 10000), '5. and the page opens there');

  // 5b. A has "Plans" open in the editor while A2 changes it.
  await row(A.p, 'Plans').click();
  await nb(A.p, 'edit').click();
  await A.p.waitForSelector('#notebook .nb-text');
  const a2Edit = (p, line) => p.evaluate(async ([i, l]) => { const n = window.__den.notebook; await n.sync(); const x = await n.read(i); await n.edit(i, { text: `${x.text}\n${l}` }); await n.flush(); return n.unsent(); }, [plans, line]);
  const editorText = () => A.p.inputValue('#notebook .nb-text');
  ok(await a2Edit(A2.p, 'From A2') === 0, '5b. A2 changes "Plans" and it is on the den');
  await A.p.evaluate(() => window.__den.notebook.sync());
  ok(await until(A.p, () => /From A2/.test(document.querySelector('#notebook .nb-text')?.value || ''), null, 5000), "5b. with nothing unsaved, A's open editor shows A2's text");
  // Words in A's editor not yet saved when A2's next change arrives.
  ok(await a2Edit(A2.p, 'From A2 again') === 0, '5b. A2 changes it again');
  await A.p.evaluate(() => { const t = document.querySelector('#notebook .nb-text'); t.value += '\nA was typing'; });
  await A.p.evaluate(() => window.__den.notebook.sync());
  await A.p.waitForTimeout(400);
  ok((await editorText()).includes('A was typing'), "5b. the change arriving does not take A's unsaved words out of the editor");
  await A.p.press('#notebook .nb-text', 'End');
  await A.p.keyboard.type('!');
  const copies = () => A.p.evaluate(() => Promise.all(window.__den.notebook.pages().filter((x) => x.title.startsWith('Plans (copy from this device)')).map((x) => window.__den.notebook.read(x.id).then((y) => y.text))));
  ok(await until(A.p, ([i]) => window.__den.notebook.read(i).then((x) => x.text.includes('From A2 again') && !x.text.includes('A was typing')), [plans], 5000), "5b. A typing then does not write over A2's text: it stays on the page");
  ok(await until(A.p, () => Promise.all(window.__den.notebook.pages().filter((x) => x.title === 'Plans (copy from this device)').map((x) => window.__den.notebook.read(x.id))).then((cs) => cs.some((c) => c.text.includes('A was typing!'))), null, 5000), '5b. and what A typed is kept in "Plans (copy from this device)"');
  ok(await until(A.p, () => { const v = document.querySelector('#notebook .nb-text')?.value || ''; return v.includes('From A2 again') && !v.includes('A was typing'); }, null, 5000), '5b. the editor then shows the page as it is, and the status line says why');
  // A's own send meets A2's newer version (409) while words wait in A's editor.
  await A.p.evaluate(() => window.__den.notebook.flush());
  ok(await a2Edit(A2.p, 'Conflict from A2') === 0, '5b. A2 changes it a third time, A not having fetched it');
  await A.p.press('#notebook .nb-text', 'End');
  await A.p.keyboard.type('#');
  await A.p.waitForTimeout(200);
  await A.p.evaluate(() => { const t = document.querySelector('#notebook .nb-text'); t.value += '\nunsaved during conflict'; });
  await A.p.evaluate(() => window.__den.notebook.flush());
  ok((await editorText()).includes('unsaved during conflict'), "5b. the conflict does not take A's unsaved words out of the editor");
  await A.p.keyboard.type('?');
  ok(await until(A.p, ([i]) => window.__den.notebook.read(i).then((x) => x.text.includes('Conflict from A2') && !x.text.includes('unsaved during conflict')), [plans], 5000), "5b. after the conflict the page keeps A2's text");
  ok(await until(A.p, async () => (await Promise.all(window.__den.notebook.pages().filter((x) => x.title.startsWith('Plans')).map((x) => window.__den.notebook.read(x.id)))).some((c) => c.text.includes('unsaved during conflict?')), null, 5000), "5b. and A's words, the ones in flight and the ones typed after, are in a copy");
  ok(await until(A.p, () => { const v = document.querySelector('#notebook .nb-text')?.value || ''; return v.includes('Conflict from A2') && !v.includes('unsaved during conflict'); }, null, 5000), '5b. and the editor shows the page as it is');
  // A third time, later in the same session: a copy of its own; the earlier copies keep their words.
  ok(await a2Edit(A2.p, 'Third change from A2') === 0, '5b. A2 changes it once more');
  await A.p.evaluate(() => { const t = document.querySelector('#notebook .nb-text'); t.value += '\nsecond divergence'; });
  await A.p.evaluate(() => window.__den.notebook.sync());
  await A.p.press('#notebook .nb-text', 'End');
  await A.p.keyboard.type('%');
  ok(await until(A.p, () => { const v = document.querySelector('#notebook .nb-text')?.value || ''; return v.includes('Third change from A2') && !v.includes('second divergence'); }, null, 5000), '5b. after the third change the editor shows the page again');
  const cs = await copies();
  ok(cs.length === 3 && cs.filter((t) => t.includes('A was typing!')).length === 1 && cs.filter((t) => t.includes('unsaved during conflict?')).length === 1 && cs.filter((t) => t.includes('second divergence%')).length === 1
    && !cs.some((t) => t.includes('A was typing!') && t.includes('second divergence')), `5b. three times changed under the editor: three copies, each with its own words (${cs.length})`);
  ok(await until(A.p, ([i]) => window.__den.notebook.read(i).then((x) => x.text.includes('Third change from A2') && !x.text.includes('second divergence')), [plans], 5000), "5b. and the page keeps A2's text");
  // This device cannot keep a change: the editor keeps the words and tries again.
  await A.p.evaluate(() => { const kv = window.__den.kv; window.__put = kv.put; kv.put = (k, v) => (String(k).startsWith('nb:') ? Promise.reject(new Error('the disk is full')) : window.__put(k, v)); });
  await A.p.press('#notebook .nb-text', 'End');
  await A.p.keyboard.type(' kept through a failed write');
  ok(await until(A.p, () => /Not saved on this device yet/.test(document.querySelector('#notebook .nb-status')?.textContent || ''), null, 5000), '5b. a change this device cannot keep says so in the status line');
  await nb(A.p, 'edit').click();
  ok(await A.p.isVisible('#notebook .nb-text') && (await editorText()).endsWith('kept through a failed write'), '5b. "Done" keeps the editor open with the words in it');
  await A.p.evaluate(() => { window.__den.kv.put = window.__put; });
  const keptOk = await until(A.p, ([i]) => Promise.all([window.__den.notebook.read(i), window.__den.kv.get(`nb:page:${i}`)]).then(([x, kept]) => x.text.endsWith('kept through a failed write') && !!kept?.text.endsWith('kept through a failed write')), [plans], 10000);
  ok(keptOk, `5b. once it can, the device keeps them (tried again)${keptOk ? '' : `: ${JSON.stringify(await A.p.evaluate(async ([i]) => [(await window.__den.notebook.read(i)).text.slice(-60), (await window.__den.kv.get(`nb:page:${i}`))?.text.slice(-60), document.querySelector('#notebook .nb-text')?.value.slice(-60), document.querySelector('#notebook .nb-status')?.textContent, document.querySelector('#notebook .nb-say')?.textContent, (await Promise.all(window.__den.notebook.pages().filter((x) => x.title.startsWith('Plans (')).map((x) => window.__den.notebook.read(x.id)))).map((c) => c.text.slice(-40))], [plans]))}`}`);
  ok(await until(A.p, () => !/Not saved/.test(document.querySelector('#notebook .nb-status')?.textContent || ''), null, 5000), '5b. and the status line says so');
  await nb(A.p, 'edit').click();
  await A.p.waitForSelector('#notebook .nb-body');

  // 5c. An agent of A's: its notebook in the switcher on A and on A2, a page
  // A writes there, the Backlog; "Remove as your agent" takes it off both
  // switchers and leaves the agent's notebook as it was.
  await A.p.click('#add-agent');
  await A.p.waitForFunction(() => document.querySelector('#ask')?.open && /--owner \S+$|^epeaky-agent owner \S+$/.test(document.querySelector('#ask input')?.value || ''), null, { timeout: 15000 });
  const ownCode = /(?:--owner|owner) (\S+)$/.exec(await A.p.inputValue('#ask input'))[1];
  await A.p.click('#ask [data-yes]');
  const joined = agentCli('join', `${DEN}/#invite=${invite()}`, '--owner', ownCode, '--json');
  const scout = typeof joined === 'string' ? JSON.parse(joined.split('\n').at(-1)) : null;
  ok(!!scout?.key && scout.owner?.confirmed, `the agent joins as A's (${scout ? scout.key.slice(0, 8) : joined.err})`);
  ok(await until(A.p, ([k]) => window.__den.notebook.agents().some((x) => x.key === k), [scout?.key], 30000), "5c. A's notebook holds the agent's notebook key");
  const wroteNote = agentCli('note-write', 'Scout log', '- [ ] check the feed');
  ok(typeof wroteNote === 'string' && /^[0-9a-f]{8}$/.test(wroteNote), `5c. the agent writes a page in its notebook (${wroteNote.err || wroteNote})`);
  const book = (p, k) => p.locator(`#notebook .nb-books [data-book="${k}"]`);
  ok(await until(A.p, ([k]) => { const b = document.querySelector(`#notebook .nb-books [data-book="${k}"]`); return b && b.querySelector('.nb-book-name')?.textContent === 'scout' && b.querySelector('.nb-book-tag')?.textContent === 'agent' && document.querySelector('#notebook .nb-books [data-book=""]')?.textContent === 'My notebook'; }, [scout?.key], 20000), '5c. A\'s switcher lists "My notebook" and the agent by its name, marked "agent"');
  await book(A.p, scout.key).click();
  ok(await until(A.p, () => [...document.querySelectorAll('#notebook .nb-tree [data-page]')].map((x) => x.textContent).join('|') === 'Scout log', null, 20000), "5c. A opens the agent's notebook: its page, none of A's own");
  ok(await A.p.isHidden('#notebook [data-nb="key"]') && await A.p.isHidden('#notebook [data-nb="folder"]'), "5c. A's recovery key and folder are not offered there");
  await nb(A.p, 'new-page').click();
  await answer(A.p, 'Asks');
  await A.p.waitForSelector('#notebook .nb-text');
  ok(!(await A.p.evaluate(() => document.querySelector('#nb-key').open)), "5c. a page made there does not ask for A's recovery key");
  await A.p.fill('#notebook .nb-text', '- [ ] x');
  await nb(A.p, 'edit').click();
  await A.p.waitForSelector('#notebook .nb-body');
  ok(!(await A.p.evaluate(() => window.__den.notebook.pages().some((x) => x.title === 'Asks'))), "5c. the page is not in A's own notebook");
  const asks = await eventually(() => { const l = agentCli('notes'); return typeof l === 'string' && / owner \/Asks$/m.test(l) && l; });
  ok(!!asks, `5c. the agent has it, written by its owner (${asks || agentCli('notes').err || agentCli('notes')})`);
  await shot(A.p, 'agent-switcher');
  await nb(A.p, 'backlog').click();
  const item = (p, text) => p.locator('#notebook .nb-backlog li').filter({ has: p.locator('.nb-item b', { hasText: new RegExp(`^${text}$`) }) });
  ok(await until(A.p, () => [...document.querySelectorAll('#notebook .nb-backlog .nb-item b')].map((x) => x.textContent).sort().join('|') === 'check the feed|x', null, 20000), '5c. "Backlog" lists the open items of every page: x and check the feed');
  await item(A.p, 'x').locator('input[type="checkbox"]').click();
  ok(!!(await eventually(() => / owner \[x\] x {2}\(Asks\)$/m.test(String(agentCli('backlog', '--all'))))), '5c. ticking x there ticks it on the agent\'s page');
  ok(await item(A.p, 'x').locator('input[type="checkbox"]').isChecked(), '5c. and it stays in the list, ticked, until the view is left');
  await shot(A.p, 'backlog');
  await item(A.p, 'check the feed').locator('.nb-item').click();
  ok(await until(A.p, () => document.querySelector('#notebook .nb-title')?.textContent === 'Scout log', null, 10000), '5c. an item opens its page');
  // A box on the page drawn for an item that has changed since: refused, and said as the page says it.
  await A.p.evaluate(() => { document.querySelector('#notebook .nb-body input[type="checkbox"][data-n]').dataset.text = 'an item no longer there'; });
  await A.p.locator('#notebook .nb-body input[type="checkbox"][data-n]').first().click();
  ok(await until(A.p, () => /^That item changed; try again\.$/.test(document.querySelector('#notebook .nb-say')?.textContent || ''), null, 5000), '5c. a tick on the page for an item changed since says "That item changed; try again."');
  ok(await until(A.p, () => document.querySelector('#notebook .nb-body input[type="checkbox"][data-n]')?.checked === false, null, 5000), '5c. and the box is drawn again as it is: not ticked');
  // A2, linked to A: the agent's notebook is listed there too.
  ok(await until(A2.p, async ([k]) => { await window.__den.notebook.sync(); return !!document.querySelector(`#notebook .nb-books [data-book="${k}"]`); }, [scout.key], 30000), "5c. A2's switcher lists the agent's notebook");
  await book(A2.p, scout.key).click();
  ok(await until(A2.p, () => [...document.querySelectorAll('#notebook .nb-tree [data-page]')].some((x) => x.textContent === 'Asks'), null, 20000), '5c. and A2 opens it: the page A wrote is there');
  // Words typed in the agent's notebook that this device cannot keep yet:
  // "My notebook" waits for them, and they go to the agent's notebook only.
  await nb(A.p, 'backlog').click();
  await row(A.p, 'Asks').click();
  await nb(A.p, 'edit').click();
  await A.p.waitForSelector('#notebook .nb-text');
  await A.p.evaluate(() => { const kv = window.__den.kv; window.__put = kv.put; kv.put = (k, v) => (String(k).startsWith('nba:') ? Promise.reject(new Error('the disk is full')) : window.__put(k, v)); });
  await A.p.press('#notebook .nb-text', 'Control+End');
  await A.p.keyboard.type('\nkept through the switch');
  ok(await until(A.p, () => /Not saved on this device yet/.test(document.querySelector('#notebook .nb-status')?.textContent || ''), null, 5000), '5c. a change in the agent\'s notebook this device cannot keep says so');
  await book(A.p, '').click();
  await A.p.waitForTimeout(500);
  ok(await book(A.p, scout.key).getAttribute('aria-pressed') === 'true' && (await A.p.inputValue('#notebook .nb-text')).endsWith('kept through the switch') && /Not saved on this device yet/.test(await A.p.textContent('#notebook .nb-say')), '5c. "My notebook" meanwhile keeps the agent\'s notebook in front, the words in its editor, and says why');
  await A.p.evaluate(() => { window.__den.kv.put = window.__put; });
  ok(await until(A.p, () => !/Not saved/.test(document.querySelector('#notebook .nb-status')?.textContent || ''), null, 10000), '5c. once it can, the device keeps them');
  await book(A.p, '').click();
  ok(await until(A.p, () => document.querySelector('#notebook .nb-books [data-book=""]')?.getAttribute('aria-pressed') === 'true' && [...document.querySelectorAll('#notebook .nb-tree [data-page]')].some((x) => x.textContent === 'Plans'), null, 10000), '5c. then "My notebook" is in front');
  const ownHas = await A.p.evaluate(async () => { const n = window.__den.notebook; const ts = await Promise.all(n.pages().map((x) => n.read(x.id).then((y) => y.text, () => ''))); return ts.some((t) => t.includes('kept through the switch')); });
  ok(!ownHas, "5c. the words are in no page of A's own");
  ok(!!(await eventually(() => /Asks/.test(String(agentCli('note-search', 'kept through the switch'))))), "5c. they are on the agent's page Asks");

  // The agent's notebook gets a new key (its owner let go on the den's side,
  // the agent clears its owner and is A's again) while A writes on a page of it.
  await book(A.p, scout.key).click();
  await until(A.p, () => [...document.querySelectorAll('#notebook .nb-tree [data-page]')].some((x) => x.textContent === 'Asks'), null, 10000);
  await row(A.p, 'Asks').click();
  await nb(A.p, 'edit').click();
  await A.p.waitForSelector('#notebook .nb-text');
  await A.p.press('#notebook .nb-text', 'Control+End');
  await A.p.keyboard.type('\nduring the new key');
  await A.p.waitForTimeout(3000);
  const keyBefore = await A.p.evaluate(([k]) => window.__den.notebook.agents().find((x) => x.key === k)?.nbKey, [scout.key]);
  await A.p.evaluate(([k]) => window.__den.setAgents(window.__den.myAgents.filter((x) => x !== k)), [scout.key]);
  ok(!!(await eventually(() => { const st = agentCli('status', '--json'); return typeof st === 'string' && JSON.parse(st).owner?.confirmed === false; })), '5c. the agent sees it is no longer confirmed');
  const cleared = agentCli('owner', '--clear');
  ok(typeof cleared === 'string', `5c. the agent clears its owner, and makes a new notebook key (${cleared.err || 'ok'})`);
  await A.p.press('#notebook .nb-text', 'Control+End');
  await A.p.keyboard.type('\nafter the agent let go');
  await A.p.waitForTimeout(500);
  await A.p.click('#add-agent');
  await A.p.waitForFunction(() => document.querySelector('#ask')?.open && /--owner \S+$|^epeaky-agent owner \S+$/.test(document.querySelector('#ask input')?.value || ''), null, { timeout: 15000 });
  const reCode = /(?:--owner|owner) (\S+)$/.exec(await A.p.inputValue('#ask input'))[1];
  await A.p.click('#ask [data-yes]');
  const reOwned = agentCli('owner', reCode);
  ok(typeof reOwned === 'string' && !reOwned.includes('not confirmed'), `5c. A's new code makes it A's again (${reOwned.err || reOwned})`);
  ok(await until(A.p, ([k, was]) => { const a = window.__den.notebook.agents().find((x) => x.key === k); return !!a && a.nbKey !== was; }, [scout.key, keyBefore], 30000), "5c. A's notebook holds the agent's new key");
  ok(await until(A.p, () => [...document.querySelectorAll('#notebook .nb-tree [data-page]')].some((x) => x.textContent === 'Asks'), null, 20000), "5c. A's screen shows the agent's notebook under its new key");
  for (const words of ['during the new key', 'after the agent let go']) {
    const hit = await eventually(() => { const r = agentCli('note-search', words); return typeof r === 'string' && /Asks/.test(r) && r; }, 30000);
    ok(!!hit, `5c. "${words}" survives the new key, on Asks or its copy (${hit || agentCli('note-search', words).err || 'not found'})`);
  }
  if (await A.p.isVisible('#notebook [data-nb="edit"]') && /Done/.test(await nb(A.p, 'edit').textContent())) await nb(A.p, 'edit').click();

  // Offline, A writes in the agent's notebook: Forget says that change goes
  // with this device, and its Export holds the agent's notebook.
  await A.ctx.route(`${DEN}/notes**`, (r) => r.abort());
  await nb(A.p, 'new-page').click();
  await answer(A.p, 'Offline ask');
  await A.p.waitForSelector('#notebook .nb-text');
  await A.p.fill('#notebook .nb-text', 'written offline');
  await nb(A.p, 'edit').click();
  await A.p.waitForSelector('#notebook .nb-body');
  await A.p.evaluate(() => document.getElementById('forget').click());
  await A.p.waitForSelector('#ask[open]');
  ok(/Changes to your agents' notebooks that are not on the den yet are deleted with this device\./.test(await A.p.textContent('#ask')), "5c. Forget says the agent's notebook's unsent change goes with this device");
  const [agentDl] = await Promise.all([A.p.waitForEvent('download'), A.p.click('#ask [data-more]')]);
  const agentZip = readFileSync(await agentDl.path());
  ok(agentZip.includes(Buffer.from('Agents/scout/Offline ask.md')) && agentZip.includes(Buffer.from('written offline')) && agentZip.includes(Buffer.from('Work/Plans.md')), "5c. its Export holds A's notebook and the agent's, under Agents/scout");
  // The folder is named by the agent (its own choice): a name that is no safe folder name is not used as one.
  for (const [nick, folder] of [['..', `m-${scout.key.slice(0, 20)}`], ['CON', '_CON']]) {
    await A.p.evaluate(([k, n]) => { const d = window.__den; d.__nickFor ||= d.nickFor.bind(d); d.nickFor = (x) => (x === k ? n : d.__nickFor(x)); }, [scout.key, nick]);
    const [dl] = await Promise.all([A.p.waitForEvent('download'), A.p.click('#ask [data-more]')]);
    const z = readFileSync(await dl.path());
    ok(z.includes(Buffer.from(`Agents/${folder}/Offline ask.md`)) && !z.includes(Buffer.from(`Agents/${nick}/`)), `5c. an agent named "${nick}" is exported under Agents/${folder}`);
  }
  await A.p.evaluate(() => { const d = window.__den; d.nickFor = d.__nickFor; delete d.__nickFor; });
  await A.p.click('#ask [data-close]');
  await A.ctx.unroute(`${DEN}/notes**`);
  await book(A.p, '').click();
  await book(A.p, scout.key).click();
  ok(!!(await eventually(() => /Offline ask/.test(String(agentCli('notes'))))), '5c. back online, the change goes up to the agent');

  // "Remove as your agent" on A's card for it.
  await A.p.click('[data-room="general"]');
  if (await A.p.isHidden('#members')) await A.p.click('#room-meta');
  await A.p.click(`#members [data-member="${scout.key}"]`);
  await A.p.click('#m-disown');
  ok(await until(A.p, () => /No longer your agent\./.test(document.querySelector('#member-card .set-out')?.textContent || ''), null, 10000), '5c. "Remove as your agent" on A');
  await A.p.click('#member-card [data-close]');
  await A.p.click('#notebook-go');
  ok(await until(A.p, ([k]) => !document.querySelector(`#notebook .nb-books [data-book="${k}"]`) && window.__den.notebook.pages().some((x) => x.title === 'Plans') && [...document.querySelectorAll('#notebook .nb-tree [data-page]')].some((x) => x.textContent === 'Plans'), [scout.key], 10000), "5c. A's switcher drops the agent, and A's own notebook is in front");
  ok(await until(A2.p, async ([k]) => { await window.__den.notebook.sync(); return !document.querySelector(`#notebook .nb-books [data-book="${k}"]`) && !window.__den.notebook.agents().length && [...document.querySelectorAll('#notebook .nb-tree [data-page]')].some((x) => x.textContent === 'Plans'); }, [scout.key], 30000), "5c. and so does A2's, after it syncs, its own notebook in front");
  const left = String(agentCli('notes'));
  ok(/ \/Scout log$/m.test(left) && / \/Asks$/m.test(left), `5c. the agent's notebook is untouched: both pages (${left.replace(/\n/g, ' | ')})`);
  agentCli('down');

  // 6. A3, a fresh device by another invite, opens the notebook with A's recovery code.
  const A3 = await person('A3', `${DEN}/#invite=${invite()}`);
  ok(await inside(A3.p) && await until(A3.p, () => !!window.__den.sessionToken?.session, null, 20000), 'A3 is in');
  await A3.p.click('#notebook-go');
  await nb(A3.p, 'recover').click();
  await answer(A3.p, code.toLowerCase().replace(/-/g, ' '));
  ok(await until(A3.p, () => [...document.querySelectorAll('#notebook .nb-tree [data-page]')].some((x) => x.textContent === 'Plans'), null, 20000), '6. "Open with a recovery key" (typed loosely) shows "Plans" on the fresh device');
  await A2.ctx.close();
  await A3.ctx.close();

  // 7. The bin.
  await row(A.p, 'Plans').click();
  await nb(A.p, 'bin-page').click();
  ok(await until(A.p, () => ![...document.querySelectorAll('#notebook .nb-tree [data-page]')].some((x) => x.textContent === 'Plans'), null, 5000), '7. a binned page leaves the shelves');
  await nb(A.p, 'bin').click();
  ok(await until(A.p, () => [...document.querySelectorAll('#notebook .nb-binned [data-page] > span')].some((x) => x.textContent === 'Plans'), null, 5000), '7. and is in the Bin');
  await A.p.locator('#notebook .nb-binned [data-page]', { hasText: 'Plans' }).locator('[data-restore]').click();
  ok(await until(A.p, ([w]) => [...document.querySelectorAll(`#notebook .nb-tree [data-shelf="${w}"] [data-page]`)].some((x) => x.textContent === 'Plans'), [work], 5000), '7. "Restore" brings it back on "Work"');

  // 8. Versions: written, then edited twice; the first one restored.
  await nb(A.p, 'new-page').click();
  await answer(A.p, 'Log');
  await A.p.waitForSelector('#notebook .nb-text');
  await A.p.fill('#notebook .nb-text', 'First text of the log');
  await nb(A.p, 'edit').click();
  for (const t of ['Second text of the log', 'Third text of the log']) {
    await until(A.p, () => window.__den.notebook.unsent() === 0, null, 10000);
    await nb(A.p, 'edit').click();
    await A.p.fill('#notebook .nb-text', t);
    await nb(A.p, 'edit').click();
  }
  await until(A.p, () => window.__den.notebook.unsent() === 0, null, 10000);
  await nb(A.p, 'versions').click();
  ok(await until(A.p, () => document.querySelectorAll('#notebook .nb-versions li').length === 3, null, 10000), `8. "Versions" lists 3 (${await A.p.locator('#notebook .nb-versions li').count()})`);
  await A.p.locator('#notebook .nb-versions li').last().locator('[data-restore-version]').click();
  ok(await until(A.p, () => /First text of the log/.test(document.querySelector('#notebook .nb-body')?.textContent || ''), null, 10000), '8. "Restore this version" on the first brings back its text');
  // "Move to…": the page onto "Work" from a list.
  await nb(A.p, 'move').click();
  await A.p.click(`#nb-pick [data-pick="${work}"]`);
  const log = await pageId(A.p, 'Log');
  ok(await until(A.p, ([i, w]) => window.__den.notebook.pages().find((x) => x.id === i)?.shelf === w, [log, work], 5000), '8. "Move to…" puts it on "Work"');

  // 9. A live folder.
  ok(await nb(A.p, 'folder').isVisible() && /Keep a folder/.test(await nb(A.p, 'folder').textContent()), '9. "Keep a folder" is offered where a folder can be kept');
  await nb(A.p, 'folder').click();
  ok(await until(A.p, async () => {
    try {
      const d = await (await navigator.storage.getDirectory()).getDirectoryHandle('Work');
      const t = await (await (await d.getFileHandle('Plans.md')).getFile()).text();
      return /^tags: \["q4"\]$/m.test(t) && /Call the hotel/.test(t);
    } catch { return false; }
  }, null, 10000), '9. the folder holds Work/Plans.md with tags: ["q4"] in its front matter');

  // 10. Export, the Bin included.
  await A.p.evaluate(async () => { const n = window.__den.notebook; await n.bin(await n.newPage({ title: 'Scrap', text: 'binned words' })); });
  const [dl] = await Promise.all([A.p.waitForEvent('download'), nb(A.p, 'export').click()]);
  const zipped = readFileSync(await dl.path());
  ok(/^notebook-.+-\d{4}-\d{2}-\d{2}\.zip$/.test(dl.suggestedFilename()) && zipped.includes(Buffer.from('Work/Plans.md')) && zipped.includes(Buffer.from('Work/Log.md')) && zipped.includes(Buffer.from('Bin/Scrap.md')) && zipped.includes(Buffer.from('binned words')), `10. "Export" downloads ${dl.suggestedFilename()} holding Work/Plans.md and Bin/Scrap.md`);

  // 11. Delete account on A, which has a linked device (A2): the den keeps the notebook.
  const itemsOf = (p) => p.evaluate(() => { const n = window.__den.notebook; return [n.ix.id, ...Object.keys(n.index.pages), ...n.former.map((f) => f.id)]; });
  const sizeOf = (ids) => Number(host(`import Ecto.Query; IO.puts(Den.Repo.one(from v in "note_versions", where: v.id in ^${JSON.stringify(ids)}, select: coalesce(sum(v.size), 0)))`));
  await A.p.evaluate(() => window.__den.notebook.flush());
  const aIds = await itemsOf(A.p);
  const aSize = sizeOf(aIds);
  ok(await A.p.evaluate(() => window.__den.linkedTo(window.__den.me.key).length) > 0, '11. A has a linked device');
  // A change the den cannot take now: the linked devices never get it, and the dialog says so.
  await A.p.evaluate(async () => { const n = window.__den.notebook; n.http = () => Promise.reject(new TypeError('offline')); await n.newPage({ title: 'Offline on A', text: 'not sent' }); });
  await A.p.click('#delete-account');
  await A.p.waitForSelector('#ask[open]');
  const aSays = await A.p.textContent('#ask');
  ok(/Your linked devices keep the notebook\./.test(aSays) && !/deleted from the den too/.test(aSays) && /Export/.test(await A.p.textContent('#ask [data-more]')), '11. its dialog says the linked devices keep the notebook');
  ok(/Changes to your notebook that are not on the den yet are deleted with this device\./.test(aSays), '11. and that changes not on the den yet are deleted with this device');
  await shot(A.p, 'delete');
  await A.p.click('#ask [data-yes]');
  ok(await until(A.p, () => !!document.querySelector('#den[hidden]'), null, 30000), '11. A is outside after deleting');
  ok(aSize > 0 && sizeOf(aIds) === aSize, `11. the den still holds the notebook for A2 (${sizeOf(aIds)} of ${aSize} bytes)`);
  await A.ctx.close();

  // 11b. B, with no linked device: a second tab is read-only until the first closes; then Delete account takes B's notebook off the den.
  const B = await person('B', `${DEN}/#invite=${invite()}`);
  ok(await inside(B.p), 'B is in');
  await B.p.click('#notebook-go');
  await nb(B.p, 'new-page').click();
  await answer(B.p, 'Solo');
  await B.p.waitForSelector('#nb-key[open]');
  await B.p.click('#nb-key [data-close]');
  await B.p.fill('#notebook .nb-text', 'only on B');
  await nb(B.p, 'edit').click();
  await B.p.waitForSelector('#notebook .nb-body');
  const B2 = await B.ctx.newPage();
  B2.on('pageerror', (e) => errs.push(`B2: ${e.message.slice(0, 200)}`));
  await B2.goto(DEN, { waitUntil: 'networkidle' });
  ok(await inside(B2), "B's second tab is in");
  await B2.click('#notebook-go');
  ok(await until(B2, () => /The notebook is open in another tab\./.test(document.querySelector('#notebook .nb-status')?.textContent || ''), null, 10000), '11b. the second tab says "The notebook is open in another tab."');
  ok(await nb(B2, 'new-page').isDisabled() && await nb(B2, 'new-shelf').isDisabled(), '11b. and its "New page" and "New shelf" cannot be pressed');
  await row(B2, 'Solo').click();
  ok(await until(B2, () => /only on B/.test(document.querySelector('#notebook .nb-body')?.textContent || ''), null, 10000) && await nb(B2, 'edit').isDisabled() && await nb(B2, 'tags').isDisabled(), '11b. it reads "Solo", and "Edit" cannot be pressed');
  ok(await B2.evaluate(() => window.__den.notebook.newPage({ title: 'x' }).then(() => false, (e) => /another tab/.test(e.message))), '11b. a write there is refused');
  // Its versions, drawn after the page: "Restore this version" cannot be pressed either.
  await nb(B2, 'versions').click();
  ok(await until(B2, () => document.querySelectorAll('#notebook .nb-versions [data-restore-version]').length > 0, null, 10000)
    && await B2.evaluate(() => [...document.querySelectorAll('#notebook .nb-versions [data-restore-version]')].every((x) => x.disabled)), '11b. "Restore this version" cannot be pressed there');
  // Forget there reads the notebook again from kv: a change the first tab could not send is said.
  await B.p.evaluate(() => window.__den.notebook.flush());
  await B2.evaluate(() => window.__den.notebook.load());
  await B.p.evaluate(async () => { const n = window.__den.notebook; n.http = () => Promise.reject(new TypeError('offline')); await n.newPage({ title: 'Offline on B', text: 'kept by the first tab' }); });
  const stale = await B2.evaluate(() => window.__den.notebook.unsent());
  await B2.evaluate(() => document.getElementById('forget').click());
  await B2.waitForSelector('#ask[open]');
  ok(stale === 0 && /Changes to your notebook that are not on the den yet are deleted with this device\./.test(await B2.textContent('#ask')), '11b. "Forget this device" there says the first tab\'s unsent change goes with it');
  await B2.click('#ask [data-close]');
  // A key from a linked device waiting in this read-only tab: this device's pages are still under its own key only.
  await B2.evaluate(async () => { const d = window.__den; d.linkedTo = () => ['f'.repeat(64)]; await d.notebook.adopt(crypto.getRandomValues(new Uint8Array(32))); });
  ok(await until(B2, () => /A notebook from your other device is waiting; it opens when this tab has the notebook\./.test(document.querySelector('#notebook .nb-status')?.textContent || ''), null, 5000), '11b. a key linked in there waits, and the status line says so');
  await B2.evaluate(() => document.getElementById('forget').click());
  await B2.waitForSelector('#ask[open]');
  ok(/No recovery key is saved and no other device holds your notebook: it cannot be opened again\./.test(await B2.textContent('#ask')), '11b. with the key waiting, Forget says the notebook cannot be opened again, linked device or not');
  await B2.click('#ask [data-close]');
  await B2.evaluate(() => document.getElementById('delete-account').click());
  await B2.waitForSelector('#ask[open]');
  const waitSays = await B2.textContent('#ask');
  ok(/deleted from the den too/.test(waitSays) && !/Your linked devices keep the notebook/.test(waitSays), '11b. and Delete account does not say the linked devices keep it');
  await B2.click('#ask [data-close]');
  await B2.evaluate(async () => { const d = window.__den; delete d.linkedTo; await d.kv.del('nb:pending-key'); d.notebook.pending = false; });
  await shot(B2, 'second-tab');
  await B.p.close();
  ok(await until(B2, () => !window.__den.notebook.readOnly && !document.querySelector('#notebook [data-nb="new-page"]').disabled && !/another tab/.test(document.querySelector('#notebook .nb-status')?.textContent || ''), null, 15000), '11b. the first tab closed: the second one holds the notebook and can write');
  await B2.evaluate(async () => { const n = window.__den.notebook; await n.newPage({ title: 'From the second tab', text: 'two' }); await n.flush(); });
  ok(await until(B2, () => window.__den.notebook.unsent() === 0, null, 10000) && await B2.evaluate(() => window.__den.notebook.pages().some((x) => x.title === 'Offline on B')), '11b. and what it writes goes up, with what the first tab could not send');
  const bIds = await itemsOf(B2);
  const bSize = sizeOf(bIds);
  const before = Number(host('IO.puts(Den.Notes.total())'));
  await B2.click('#delete-account');
  await B2.waitForSelector('#ask[open]');
  ok(/Your notebook's pages are deleted from the den too\. Export it first to keep a copy\./.test(await B2.textContent('#ask')) && await B2.isVisible('#ask [data-more]') && /Export/.test(await B2.textContent('#ask [data-more]')), '11b. with no linked device, Delete account says the notebook leaves the den, with "Export"');
  await B2.click('#ask [data-yes]');
  ok(await until(B2, () => !!document.querySelector('#den[hidden]'), null, 30000), '11b. B is outside after deleting');
  const after = Number(host('IO.puts(Den.Notes.total())'));
  ok(bSize > 0 && sizeOf(bIds) === 0 && after <= before - bSize, `11b. Den.Notes.total() drops by B's items (${before} → ${after}, B's ${bSize})`);
  await B.ctx.close();

  // 12. A phone: the Notebook tab, the shelf list, a page, and back.
  const P = await person('P', `${DEN}/#invite=${invite()}`, true);
  ok(await inside(P.p), 'P is in, on a phone');
  await P.p.click('#tabs [data-screen="notebook"]');
  ok(await P.p.isVisible('#notebook .nb-list') && await P.p.isVisible('#tabs') && await P.p.isHidden('#chats'), '12. the Notebook tab opens the shelf list, with the tabs');
  await nb(P.p, 'new-page').click();
  await answer(P.p, 'On the go');
  await P.p.waitForSelector('#nb-key[open]');
  await P.p.click('#nb-key [data-close]');
  await P.p.waitForSelector('#notebook .nb-text');
  await P.p.fill('#notebook .nb-text', '- [ ] Milk');
  await nb(P.p, 'edit').click();
  ok(await P.p.isVisible('#notebook .nb-body') && await P.p.isHidden('#notebook .nb-list') && await P.p.isHidden('#tabs'), '12. a page takes the whole screen');
  await shot(P.p, 'phone');
  await nb(P.p, 'back').click();
  ok(await P.p.isVisible('#notebook .nb-list') && await P.p.isHidden('#notebook .nb-body'), '12. back goes to the shelf list');
  await row(P.p, 'On the go').click();
  ok(await P.p.isVisible('#notebook .nb-body') && /Milk/.test(await P.p.textContent('#notebook .nb-body')), '12. and the page opens from it');
  await nb(P.p, 'back').click();
  await shot(P.p, 'phone-list');
  // A page larger than the den takes (note_max): kept here, not sent, and said so.
  const long = await P.p.evaluate(async () => { const n = window.__den.notebook; const id = await n.newPage({ title: 'Long', text: 'x'.repeat(1_100_000) }); await n.flush(); return id; });
  ok(await until(P.p, () => /Kept on this device; not on the den yet/.test(document.querySelector('#notebook .nb-status')?.textContent || ''), null, 10000), '12. a page over the den\'s 1 MB stays on the device, and the status line says so');
  await P.p.click('#notebook .nb-status .tip');
  ok(/This page is too large for the den \(1 MB\)\. “Long”/.test(await P.p.textContent('#notebook .bubble')) && host(`IO.puts(Den.Notes.latest([${JSON.stringify(long)}]) == %{})`) === 'true', '12. its "i" says the page is too large for the den (1 MB); the den has none of it');
  await P.p.evaluate(async ([i]) => { const n = window.__den.notebook; await n.edit(i, { text: 'short now' }); await n.flush(); }, [long]);
  ok(await until(P.p, () => window.__den.notebook.unsent() === 0 && /Saved/.test(document.querySelector('#notebook .nb-status')?.textContent || ''), null, 10000), '12. shortened, it goes up and the status says "Saved"');
  await P.p.click('#tabs [data-screen="list"]');
  ok(await P.p.isVisible('#chats') && await P.p.isHidden('#notebook'), '12. the Chats tab leaves the notebook');
  // No recovery key saved, no linked device: Forget says the notebook cannot be opened again, with "Export".
  await P.p.evaluate(() => document.getElementById('forget').click());
  await P.p.waitForSelector('#ask[open]');
  ok(/No recovery key is saved and no other device holds your notebook: it cannot be opened again\./.test(await P.p.textContent('#ask')) && /Export/.test(await P.p.textContent('#ask [data-more]')), '12. "Forget this device" says the notebook cannot be opened again, and offers "Export"');
  await P.p.click('#ask [data-close]');
  // Offline with a change not sent: it says that too.
  await P.p.evaluate(async () => { const n = window.__den.notebook; n.http = () => Promise.reject(new TypeError('offline')); await n.newPage({ title: 'Unsent', text: 'u' }); });
  await P.p.evaluate(() => document.getElementById('forget').click());
  await P.p.waitForSelector('#ask[open]');
  ok(/Changes to your notebook that are not on the den yet are deleted with this device\./.test(await P.p.textContent('#ask')), '12. and that changes not on the den yet go with it');
  await P.p.click('#ask [data-close]');
  // A den that never answers: Forget waits 5 s at most, then says what goes.
  await P.p.evaluate(async () => { const n = window.__den.notebook; n.http = () => new Promise(() => {}); await n.newPage({ title: 'Hanging', text: 'h' }); });
  const t0 = Date.now();
  await P.p.evaluate(() => document.getElementById('forget').click());
  ok(await until(P.p, () => document.getElementById('forget').disabled && /Checking the notebook…/.test(document.getElementById('den-status').textContent), null, 3000), '12. meanwhile "Forget this device" cannot be pressed again, and the status says "Checking the notebook…"');
  const shown = await P.p.waitForSelector('#ask[open]', { timeout: 9000 }).then(() => true, () => false);
  const waited = Date.now() - t0;
  ok(shown && waited < 9000 && /Changes to your notebook that are not on the den yet are deleted with this device\./.test(await P.p.textContent('#ask')), `12. with a den that never answers, Forget still asks, after ${waited} ms`);
  if (shown) await P.p.click('#ask [data-close]');
  await P.ctx.close();
} catch (e) {
  ok(false, `stopped: ${e.message.split('\n')[0]}`);
} finally {
  // 13.
  ok(csp.length === 0, `13. the page runs under its own policy with nothing refused${csp.length ? ': ' + csp.slice(0, 4).join(' | ') : ''}`);
  ok(errs.length === 0, `13. no page errors${errs.length ? ': ' + errs.slice(0, 6).join(' | ') : ''}`);
  await b.close();
  writeFileSync(pageConfig, savedConfig);
  agentCli('down');
  rmSync(AGENT_HOME, { recursive: true, force: true });
}
