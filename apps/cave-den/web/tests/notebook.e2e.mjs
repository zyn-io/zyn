// The Notebook in a real browser, its policy enforced: a page written, kept
// through a reload at once, put on a shelf and tagged; sealed on the den; on a
// linked device and on a fresh one through its recovery key; the bin, versions,
// a live folder (OPFS standing in for a folder on disk) and the export; Delete
// account taking it off the den; and the phone layout.
//
//   (cd ../server && mix phx.server)       # the dev den on :4000, never :4200
//   ./build.sh ../server/priv/page          # its page
//   node tests/notebook.e2e.mjs            (CHROMIUM=… for another Chrome)
import { createRequire } from 'node:module';
import { execFileSync } from 'node:child_process';
import { readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { toggleCheck } from '../notebook-md.js';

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
const row = (p, title) => p.locator('#notebook .nb-tree [data-page]', { hasText: title }).first();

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
  await A.p.fill('#notebook .nb-text', PLANS);
  await nb(A.p, 'edit').click();
  ok(await until(A.p, () => document.querySelector('#nb-key')?.open && /The den cannot read your notebook and cannot open it for you\. If you lose every device and have no recovery key, your notebook is gone\./.test(document.querySelector('#nb-key').textContent), null, 10000), '1. the first page written: the recovery prompt, with its disclosure inline');
  await A.p.click('#nb-key [data-nb="show-code"]');
  const code = await A.p.inputValue('#nb-key .nb-code');
  await shot(A.p, 'recovery');
  ok(/^[0-9A-Z]{5}(-[0-9A-Z]{5}){10}$/.test(code), `1. "Show the code" shows the recovery code (${code.slice(0, 11)}…)`);
  await A.p.click('#nb-key [data-close]');
  const plans = await pageId(A.p, 'Plans');
  ok(await A.p.locator('#notebook .nb-body input[type="checkbox"]').count() === 3, '1. the page reads as Markdown: three boxes, the one in code is not one');
  ok(await A.p.locator('#notebook .nb-body a').count() === 1 && /example\.org/.test(await A.p.getAttribute('#notebook .nb-body a', 'href')), '1. a javascript: link renders no link; an https one does');
  await A.p.click('#notebook .nb-body input[data-n="1"]');
  ok(await until(A.p, ([i, want]) => window.__den.notebook.read(i).then((x) => x.text === want), [plans, toggleCheck(PLANS, 1)], 5000), '1. ticking box 1 changes exactly the second "[ ]" in the text (data-n follows toggleCheck)');
  ok((await textOf(A.p, plans)).includes('- [x] Pack') && (await textOf(A.p, plans)).includes('- [ ] not a box'), '1. Pack is ticked, the line in code is not');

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
  ok(await until(A2.p, ([w]) => [...document.querySelectorAll(`#notebook .nb-tree [data-shelf="${w}"] [data-page]`)].some((x) => x.textContent.includes('Plans')), [work], 10000), '5. its Notebook shows "Plans" on "Work"');
  await row(A2.p, 'Plans').click();
  ok(await until(A2.p, () => /Book flights/.test(document.querySelector('#notebook .nb-body')?.textContent || ''), null, 10000), '5. and the page opens there');

  // 6. A3, a fresh device by another invite, opens the notebook with A's recovery code.
  const A3 = await person('A3', `${DEN}/#invite=${invite()}`);
  ok(await inside(A3.p) && await until(A3.p, () => !!window.__den.sessionToken?.session, null, 20000), 'A3 is in');
  await A3.p.click('#notebook-go');
  await nb(A3.p, 'recover').click();
  await answer(A3.p, code.toLowerCase().replace(/-/g, ' '));
  ok(await until(A3.p, () => [...document.querySelectorAll('#notebook .nb-tree [data-page]')].some((x) => x.textContent.includes('Plans')), null, 20000), '6. "Open with a recovery key" (typed loosely) shows "Plans" on the fresh device');
  await A2.ctx.close();
  await A3.ctx.close();

  // 7. The bin.
  await row(A.p, 'Plans').click();
  await nb(A.p, 'bin-page').click();
  ok(await until(A.p, () => ![...document.querySelectorAll('#notebook .nb-tree [data-page]')].some((x) => x.textContent.includes('Plans')), null, 5000), '7. a binned page leaves the shelves');
  await nb(A.p, 'bin').click();
  ok(await until(A.p, () => [...document.querySelectorAll('#notebook .nb-binned [data-page]')].some((x) => x.textContent.includes('Plans')), null, 5000), '7. and is in the Bin');
  await A.p.locator('#notebook .nb-binned [data-page]', { hasText: 'Plans' }).locator('[data-restore]').click();
  ok(await until(A.p, ([w]) => [...document.querySelectorAll(`#notebook .nb-tree [data-shelf="${w}"] [data-page]`)].some((x) => x.textContent.includes('Plans')), [work], 5000), '7. "Restore" brings it back on "Work"');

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

  // 10. Export.
  const [dl] = await Promise.all([A.p.waitForEvent('download'), nb(A.p, 'export').click()]);
  const zipped = readFileSync(await dl.path());
  ok(/^notebook-.+-\d{4}-\d{2}-\d{2}\.zip$/.test(dl.suggestedFilename()) && zipped.includes(Buffer.from('Work/Plans.md')) && zipped.includes(Buffer.from('Work/Log.md')), `10. "Export" downloads ${dl.suggestedFilename()} holding Work/Plans.md`);

  // 11. Delete account: the dialog names the notebook, and its items leave the den.
  const ids = await A.p.evaluate(() => { const n = window.__den.notebook; return [n.ix.id, ...Object.keys(n.index.pages), ...n.former.map((f) => f.id)]; });
  const sizeOf = () => Number(host(`import Ecto.Query; IO.puts(Den.Repo.one(from v in "note_versions", where: v.id in ^${JSON.stringify(ids)}, select: coalesce(sum(v.size), 0)))`));
  const before = Number(host('IO.puts(Den.Notes.total())'));
  const mine = sizeOf();
  await A.p.click('#delete-account');
  await A.p.waitForSelector('#ask[open]');
  ok(/Your notebook's pages are deleted from the den too\. Export it first to keep a copy\./.test(await A.p.textContent('#ask')) && await A.p.isVisible('#ask [data-more]') && /Export/.test(await A.p.textContent('#ask [data-more]')), '11. Delete account shows the notebook line and an "Export" button');
  await shot(A.p, 'delete');
  await A.p.click('#ask [data-yes]');
  ok(await until(A.p, () => !!document.querySelector('#den[hidden]'), null, 30000), '11. A is outside after deleting');
  const after = Number(host('IO.puts(Den.Notes.total())'));
  ok(mine > 0 && sizeOf() === 0 && after <= before - mine, `11. Den.Notes.total() drops by A's items (${before} → ${after}, A's ${mine})`);
  await A.ctx.close();

  // 12. A phone: the Notebook tab, the shelf list, a page, and back.
  const P = await person('P', `${DEN}/#invite=${invite()}`, true);
  ok(await inside(P.p), 'P is in, on a phone');
  await P.p.click('#tabs [data-screen="notebook"]');
  ok(await P.p.isVisible('#notebook .nb-list') && await P.p.isVisible('#tabs') && await P.p.isHidden('#chats'), '12. the Notebook tab opens the shelf list, with the tabs');
  await nb(P.p, 'new-page').click();
  await answer(P.p, 'On the go');
  await P.p.waitForSelector('#notebook .nb-text');
  await P.p.fill('#notebook .nb-text', '- [ ] Milk');
  await nb(P.p, 'edit').click();
  await P.p.waitForSelector('#nb-key[open]');
  await P.p.click('#nb-key [data-close]');
  ok(await P.p.isVisible('#notebook .nb-body') && await P.p.isHidden('#notebook .nb-list') && await P.p.isHidden('#tabs'), '12. a page takes the whole screen');
  await shot(P.p, 'phone');
  await nb(P.p, 'back').click();
  ok(await P.p.isVisible('#notebook .nb-list') && await P.p.isHidden('#notebook .nb-body'), '12. back goes to the shelf list');
  await row(P.p, 'On the go').click();
  ok(await P.p.isVisible('#notebook .nb-body') && /Milk/.test(await P.p.textContent('#notebook .nb-body')), '12. and the page opens from it');
  await nb(P.p, 'back').click();
  await shot(P.p, 'phone-list');
  await P.p.click('#tabs [data-screen="list"]');
  ok(await P.p.isVisible('#chats') && await P.p.isHidden('#notebook'), '12. the Chats tab leaves the notebook');
  await P.ctx.close();
} catch (e) {
  ok(false, `stopped: ${e.message.split('\n')[0]}`);
} finally {
  // 13.
  ok(csp.length === 0, `13. the page runs under its own policy with nothing refused${csp.length ? ': ' + csp.slice(0, 4).join(' | ') : ''}`);
  ok(errs.length === 0, `13. no page errors${errs.length ? ': ' + errs.slice(0, 6).join(' | ') : ''}`);
  await b.close();
  writeFileSync(pageConfig, savedConfig);
}
