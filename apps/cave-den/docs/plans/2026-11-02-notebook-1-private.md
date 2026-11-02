# Notebook, part 1: private pages, implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Each person has a private notebook in each den. It holds pages of
Markdown text arranged on shelves with tags, and it has search, versions and
a bin. The den stores it encrypted. Linked devices share it, a recovery key
opens it on a new device, and it is also kept in a local folder and can be
exported.

**Architecture:** The den gets a store keyed by item id that never expires
(`Den.Notes`). Each item has numbered versions, and a write is a
compare-and-swap guarded by the hash of a write secret. The den never knows
who owns an item. The client is `web/notebook.js` (class `Notebook`, owned
by `DenClient` as `client.notebook`). It keeps every change in the device's
IndexedDB first, then sends it to the den. The notebook key (32 random
bytes) derives the id, key and write secret of the index. The index lists
shelves and pages, and each page has its own random key and write secret
(ready for sharing in part 2). Pages are Markdown and are drawn by a small
parser that builds DOM nodes, never HTML strings. Files, tasks, sharing,
live editing and agents are later parts.

**Tech Stack:** Elixir/Phoenix + Ecto SQLite (server), plain ES modules and
WebCrypto (HKDF, AES-GCM, ECDH P-256), File System Access API, node:test,
ExUnit, Playwright with system Chrome.

**Spec:** apps/cave-den/docs/specs/2026-11-01-notebook.md

## Global Constraints

- One client: `web/den.js` with the page; new modules are plain ES modules
  copied by `web/build.sh` and `agent/build.sh`. No framework, no new
  dependency, nothing fetched from a CDN.
- Nothing readable reaches the den. Page text, titles, tags, shelf names and
  search words never leave the device unencrypted. The den sees ids, sizes,
  version numbers and times only.
- Item id: 64 lowercase hex. Write secret: 64 hex; the den keeps only its
  SHA-256 and compares with `Plug.Crypto.secure_compare`.
- Limits (in `Den.Limits`, settable through `DEN_LIMITS`):
  `note_max` 1_000_000 (bytes of one version),
  `note_bytes` 100_000_000 (per device per day),
  `note_writes` 5_000 (per device per day),
  `notes_bytes` 5_000_000_000 (the whole den's notebook store),
  `note_versions` 50 (kept per item; the oldest dropped beyond that).
  `min_free_bytes` applies as for files.
- Notes are not under `retention_days` and are not touched by
  `Den.Rooms.sweep`.
- Sealing: AES-256-GCM, 12-byte random IV prepended, additional data
  `epeaky-note|<id>`. Derivations: HKDF-SHA256, empty salt, info strings
  `epeaky notebook index id`, `epeaky notebook index key`,
  `epeaky notebook index write`, `epeaky notebook link`.
- Recovery code: the 32-byte key plus the first 2 bytes of its SHA-256,
  Crockford base32, 55 characters in 11 groups of 5 joined by `-`.
- Every change is written to IndexedDB before the den is asked; the den copy
  goes up within 2 s of the last change and on `pagehide`.
- Copy rule (~/.claude/CLAUDE.md): plain labels, no slogans; anything that
  needs explaining goes behind an "i". The labels:
  "Notebook", "New page", "New shelf", "Edit", "Done", "Move to…", "Tags",
  "Search", "Bin", "Restore", "Versions", "Restore this version",
  "Keep a folder", "Reconnect folder", "Export", "Recovery key",
  "Save to a passkey", "Show the code", "Open with a recovery key".
- Disclosures shown inline before acting:
  - on the recovery prompt: "The den cannot read your notebook and cannot
    open it for you. If you lose every device and have no recovery key, your
    notebook is gone."
  - in the Delete account dialog: "Your notebook's pages are deleted from
    the den too. Export it first to keep a copy."
- Tests: `cd server && mix test`; `cd web && npm test`; the new
  `node tests/notebook.e2e.mjs` against the dev den (`mix phx.server`, never
  the :4200 den); `node tests/den.e2e.mjs` still passes.
- Commit only files this plan names (the zyn tree is shared). Publish with
  `scripts/den/sync.sh` only after the user says so.

## Review Focus

1. **The tab closes mid-sentence.** What was typed 300 ms before the close
   is there after a reload. Test: Task 9, the e2e types, then reloads at
   once.
2. **The den can't be reached, or refuses a write (429, 507, offline).**
   Changes stay on the device, the page says so plainly, and they go up on
   the next sync. Test: Task 5, `unsent changes survive a failing den`.
3. **Two linked devices edit the same page while apart.** Neither text is
   lost: the later writer keeps the den's version and saves its own text as
   "*title* (copy from this device)". Test: Task 5, `a conflict keeps both
   texts`.
4. **Awkward titles:** `/`, `..`, `:`, emoji, the same title twice, 300
   characters, a title that is empty. They give safe, unique file names in
   the folder and the export. Test: Task 7, `paths are safe and unique`.
5. **A recovery code with typing mistakes** (lowercase, spaces, O for 0,
   I/L for 1) still opens the notebook. A wrong code gives "That recovery
   key is not right: check each group." and never creates an empty
   notebook. Test: Task 3, `recovery codes forgive typing, not wrong
   keys`, and Task 5, `recover never makes a new notebook`.

---

### Task 1: The den's notebook store

**Files:**
- Create: `server/priv/repo/migrations/20261102000000_den_notes.exs`
- Create: `server/lib/den/notes.ex`
- Modify: `server/lib/den/limits.ex` (five keys, moduledoc lines)
- Modify: `server/config/runtime.exs:142` (the `DEN_LIMITS` names list and its error text)
- Test: `server/test/den/notes_test.exs`

**Interfaces:**
- Produces:
  - `Den.Notes.put(id :: String.t, write :: String.t, base :: non_neg_integer, bytes :: binary) :: {:ok, version :: pos_integer} | {:error, :conflict, current :: non_neg_integer} | {:error, :forbidden} | {:error, :size} | {:error, :full}`
  - `Den.Notes.get(id, version :: pos_integer | :latest) :: {:ok, %{version: integer, bytes: binary, at: DateTime.t}} | :error`
  - `Den.Notes.versions(id) :: [%{version: integer, size: integer, at: DateTime.t}]`, newest first
  - `Den.Notes.latest(ids :: [String.t]) :: %{String.t => integer}`, only ids that exist
  - `Den.Notes.delete(id, write) :: :ok | {:error, :forbidden}` (`:ok` for an id that does not exist)
  - `Den.Notes.total() :: non_neg_integer` (bytes of all kept versions)
  - Tables: `notes(id text pk, version integer, write_hash text, updated_at utc_datetime)`,
    `note_versions(id text, version integer, bytes blob, size integer, made_at utc_datetime, pk (id, version))`

- [ ] **Step 1: Write the failing tests** in `server/test/den/notes_test.exs` (`use Den.DataCase`):

```elixir
@id String.duplicate("ab", 32)
@w String.duplicate("01", 32)

test "a new item is written at version 1 and read back" do
  assert {:ok, 1} = Den.Notes.put(@id, @w, 0, "sealed")
  assert {:ok, %{version: 1, bytes: "sealed"}} = Den.Notes.get(@id, :latest)
end

test "a write must name the version it changes, with the same write secret" do
  {:ok, 1} = Den.Notes.put(@id, @w, 0, "a")
  assert {:error, :conflict, 1} = Den.Notes.put(@id, @w, 0, "b")
  assert {:error, :forbidden} = Den.Notes.put(@id, String.duplicate("02", 32), 1, "b")
  assert {:ok, 2} = Den.Notes.put(@id, @w, 1, "b")
  assert {:ok, %{bytes: "a"}} = Den.Notes.get(@id, 1)
end

test "malformed ids and secrets are refused" do
  assert {:error, :forbidden} = Den.Notes.put("x", @w, 0, "a")
  assert {:error, :forbidden} = Den.Notes.put(@id, "short", 0, "a")
end

test "at most :note_versions are kept, the oldest dropped" do
  Application.put_env(:den, :limits, %{note_versions: 3})
  for v <- 0..4, do: {:ok, _} = Den.Notes.put(@id, @w, v, "v#{v}")
  assert [5, 4, 3] = Enum.map(Den.Notes.versions(@id), & &1.version)
  assert :error = Den.Notes.get(@id, 1)
end

test "one version is at most :note_max, the den at most :notes_bytes" do
  Application.put_env(:den, :limits, %{note_max: 4, notes_bytes: 6})
  assert {:error, :size} = Den.Notes.put(@id, @w, 0, "12345")
  {:ok, 1} = Den.Notes.put(@id, @w, 0, "1234")
  assert {:error, :full} = Den.Notes.put(String.duplicate("cd", 32), @w, 0, "123")
end

test "delete needs the write secret and removes every version" do
  {:ok, 1} = Den.Notes.put(@id, @w, 0, "a")
  assert {:error, :forbidden} = Den.Notes.delete(@id, String.duplicate("02", 32))
  assert :ok = Den.Notes.delete(@id, @w)
  assert :error = Den.Notes.get(@id, :latest)
  assert Den.Notes.total() == 0
end

test "latest names only items that exist" do
  {:ok, 1} = Den.Notes.put(@id, @w, 0, "a")
  assert Den.Notes.latest([@id, String.duplicate("cd", 32)]) == %{@id => 1}
end

test "the sweeper leaves notes alone" do
  {:ok, 1} = Den.Notes.put(@id, @w, 0, "a")
  Den.Sweeper.run()
  assert {:ok, _} = Den.Notes.get(@id, :latest)
end
```

Add `on_exit(fn -> Application.delete_env(:den, :limits) end)` in `setup`.

- [ ] **Step 2: Run them, see them fail**

Run: `cd server && mix test test/den/notes_test.exs`
Expected: FAIL, `Den.Notes.put/4 is undefined`.

- [ ] **Step 3: Migration, limits, `Den.Notes`**

Migration as in Interfaces, plus `create index(:note_versions, [:id])`.
`Den.Limits` defaults: `note_max: 1_000_000, note_bytes: 100_000_000,
note_writes: 5_000, notes_bytes: 5_000_000_000, note_versions: 50`, and add
them to the `DEN_LIMITS` list in `runtime.exs`. `put/4` runs in one
`Repo.transaction`. A new id needs `base == 0` and stores
`sha256(write)` hex. An existing id needs a matching hash (forbidden
otherwise) and `base == version` (conflict otherwise). The `:full` check is
`total() + byte_size(bytes) > Den.Limits.get(:notes_bytes)`. Delete the
oldest versions beyond `:note_versions` in the same transaction.

- [ ] **Step 4: Run them, see them pass**

Run: `cd server && mix test test/den/notes_test.exs && mix test`
Expected: all pass.

- [ ] **Step 5: Commit**

```bash
git add server/priv/repo/migrations/20261102000000_den_notes.exs server/lib/den/notes.ex server/lib/den/limits.ex server/config/runtime.exs server/test/den/notes_test.exs
git commit -m "den: notebook store (versions, write secrets, limits)"
```

---

### Task 2: The notes over HTTP

**Files:**
- Create: `server/lib/den_web/session.ex` (the admitted device, moved out of `BlobController`)
- Create: `server/lib/den_web/controllers/note_controller.ex`
- Modify: `server/lib/den_web/controllers/blob_controller.ex` (use `DenWeb.Session.device/1`)
- Modify: `server/lib/den_web/router.ex` (scope `/notes`, pipeline `:blob`)
- Modify: `server/lib/den_web/cors.ex` (methods unchanged; allow headers `x-note-write, x-note-base`; expose `x-note-version, x-note-at`)
- Modify: `server/lib/den_web/controllers/door_controller.ex:58` (`ways` adds `note_max`)
- Test: `server/test/den_web/notes_http_test.exs`

**Interfaces:**
- Consumes: `Den.Notes.*` (Task 1), `Den.Rooms.quota/4`, `Den.Limits.disk_ok?/0`.
- Produces:
  - `DenWeb.Session.device(conn) :: {:ok, key} | :error`
  - Routes, all `Authorization: Bearer <session>`, 401 `{"error": "enter the den first"}` without:
    - `POST /notes/versions` JSON `{"ids": [...≤500]}` → `{"versions": {id: n}}`
    - `POST /notes/:id`, octet body, headers `content-length`, `x-note-write`, `x-note-base` → 200 `{"version": n}`;
      409 `{"version": current}`; 403; 413; 429 `{"error": "this device has written enough to the notebook today"}`;
      507 `{"error": "the den is full for now; try again later"}`
    - `GET /notes/:id` (or `?v=N`) → 200 octet body, headers `x-note-version`, `x-note-at` (ISO 8601); 404
    - `GET /notes/:id/versions` → `{"versions": [{"version", "size", "at"}]}`
    - `POST /notes/:id/delete` JSON `{"write": hex}` → 204; 403
  - `GET /door/ways` reply gains `"note_max"`.

- [ ] **Step 1: Write the failing tests** (`use DenWeb.ConnCase`; admit a device and sign a session as `lobby_test.exs:7` does):

```elixir
test "a page goes up and comes back, for admitted devices only"
#  401 without a session; POST with content-length 6, x-note-base 0 → version 1;
#  GET returns "sealed" with x-note-version "1"; GET ?v=1 the same.
test "a stale base gets 409 with the den's version"
test "a body longer than content-length, or past note_max, is 413 and keeps nothing"
test "quota: past note_writes a day is 429, and the item is unchanged"
#  Application.put_env(:den, :limits, %{note_writes: 1}); second write → 429.
test "versions and latest"
#  two writes; /versions lists [2, 1]; POST /notes/versions with [id, other] → %{id => 2}.
test "delete with the write secret is 204, then 404"
test "ways tells the page note_max"
```

Write each as full ExUnit with the exact status and JSON above.

- [ ] **Step 2: Run, see them fail**

Run: `cd server && mix test test/den_web/notes_http_test.exs`
Expected: FAIL (no route).

- [ ] **Step 3: Implement**

`DenWeb.Session.device/1` is `BlobController.device/1` moved as is.
`NoteController.write/2` reads the body as `BlobController` streams it, but
into memory (at most `note_max`). Charge `Den.Rooms.quota(key,
"note_write", note_writes)` and `quota(key, "note_bytes", note_bytes,
size)` before reading. Check `disk_ok?` first. Put `/notes/versions` above
`/notes/:id` in the router.

- [ ] **Step 4: Run, see them pass**

Run: `cd server && mix test`
Expected: all pass, `lobby_test.exs` blob test included.

- [ ] **Step 5: Commit**

```bash
git add server/lib/den_web/session.ex server/lib/den_web/controllers/note_controller.ex server/lib/den_web/controllers/blob_controller.ex server/lib/den_web/router.ex server/lib/den_web/cors.ex server/lib/den_web/controllers/door_controller.ex server/test/den_web/notes_http_test.exs
git commit -m "den: notes over HTTP"
```

---

### Task 3: Keys, sealing, the index, recovery codes

**Files:**
- Create: `web/notebook-core.js` (no imports; runs in a browser and in Node 20+)
- Test: `web/tests/notebook-core.test.js`

**Interfaces:**
- Produces (all exported):
  - `newKey(): Uint8Array` (32 random bytes)
  - `indexOf(nbKey: Uint8Array): Promise<{ id: string, key: Uint8Array, write: string }>` (the three HKDF infos)
  - `newPageRef(): { id: string, key: string /* b64 */, write: string }`
  - `seal(key: Uint8Array, id: string, obj: object): Promise<Uint8Array>`
  - `open(key: Uint8Array, id: string, bytes: Uint8Array): Promise<object>` (throws on a wrong key or id)
  - `recoveryCode(nbKey): Promise<string>`, `fromRecoveryCode(text): Promise<Uint8Array>`
  - `emptyIndex(): Index`, `mergeIndex(a: Index, b: Index): Index`
  - `Index = { v: 1, shelves: { [id]: { name, parent: id|null, order: number, at: number } }, pages: { [id]: { key, write, title, shelf: id|null, tags: string[], order: number, at: number, binned: number|null } }, gone: { [id]: number } }`
  - `Page = { v: 1, title: string, text: string, tags: string[], at: number }`
  - `linkSeal(peerPub: string /* b64 raw P-256 */, nbKey): Promise<{ eph, iv, sealed }>`, `linkOpen(priv: CryptoKey, box): Promise<Uint8Array>`, `linkPair(): Promise<{ priv: CryptoKey, pub: string }>`

- [ ] **Step 1: Write the failing tests:**

```js
test('the index id, key and write come from the notebook key alone', async () => {
  const k = newKey();
  assert.deepEqual(await indexOf(k), await indexOf(k));
  assert.notEqual((await indexOf(k)).id, (await indexOf(newKey())).id);
  assert.match((await indexOf(k)).id, /^[0-9a-f]{64}$/);
});
test('sealed under one id does not open under another', async () => {
  const k = newKey(); const id = 'a'.repeat(64);
  const b = await seal(k, id, { t: 'x' });
  assert.deepEqual(await open(k, id, b), { t: 'x' });
  await assert.rejects(open(k, 'b'.repeat(64), b));
});
test('recovery codes forgive typing, not wrong keys', async () => {
  const k = newKey(); const c = await recoveryCode(k);
  assert.match(c, /^([0-9A-HJKMNP-TV-Z]{5}-){10}[0-9A-HJKMNP-TV-Z]{5}$/);
  const sloppy = c.toLowerCase().replaceAll('-', ' ').replaceAll('0', 'o').replaceAll('1', 'l');
  assert.deepEqual(await fromRecoveryCode(sloppy), k);
  const wrong = (c[0] === 'A' ? 'B' : 'A') + c.slice(1);
  await assert.rejects(fromRecoveryCode(wrong), /That recovery key is not right: check each group\./);
});
test('merge: newest entry wins, gone wins over older entries, nothing else is lost', () => {
  // a has page p1 at 1 and shelf s1; b has p1 retitled at 2 and p2; gone p3 at 5 vs p3 at 4.
  // merged: p1 from b, p2 kept, s1 kept, p3 absent, gone.p3 kept.
});
test('a notebook key sealed to a linked device opens only there', async () => {
  const bDevice = await linkPair(); const other = await linkPair(); const k = newKey();
  const box = await linkSeal(bDevice.pub, k);
  assert.deepEqual(await linkOpen(bDevice.priv, box), k);
  await assert.rejects(linkOpen(other.priv, box));
});
```

- [ ] **Step 2: Run, see them fail**

Run: `cd web && node --test tests/notebook-core.test.js`
Expected: FAIL, cannot find `notebook-core.js`.

- [ ] **Step 3: Implement `web/notebook-core.js`**

WebCrypto only (`globalThis.crypto.subtle`). `fromRecoveryCode` maps
`O→0`, `I/L→1`, drops everything outside the alphabet, and needs exactly 55
characters with matching check bytes. `linkSeal` makes an ephemeral P-256
pair. Its AES key is HKDF over the ECDH bits, info `epeaky notebook link`.

- [ ] **Step 4: Run, see them pass**

Run: `cd web && node --test tests/notebook-core.test.js`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add web/notebook-core.js web/tests/notebook-core.test.js
git commit -m "den: notebook keys, sealing, index merge, recovery codes"
```

---

### Task 4: Markdown, drawn without HTML strings

**Files:**
- Create: `web/notebook-md.js`
- Test: `web/tests/notebook-md.test.js`

**Interfaces:**
- Produces:
  - `parse(text: string): Block[]` where
    `Block = {t:'h', level:1..6, kids:Inline[]} | {t:'p', kids} | {t:'list', ordered:boolean, items:{check:null|boolean, kids:Inline[]}[]} | {t:'quote', blocks:Block[]} | {t:'code', lang:string, text:string} | {t:'table', head:Inline[][], rows:Inline[][][]} | {t:'hr'}`
    and `Inline = string | {t:'b'|'i'|'code', kids|text} | {t:'a', href:string, kids} | {t:'page', title:string}`
  - `render(blocks: Block[], doc: Document, openPage: (title) => void): DocumentFragment` (createElement and textContent only)
  - `toggleCheck(text: string, n: number): string` (flips the n-th `- [ ]` / `- [x]`)

- [ ] **Step 1: Write the failing tests** for `parse` and `toggleCheck` (Node has no DOM; `render` is covered by the e2e):

```js
test('headings, lists, checklists, quotes, code, tables, rules', () => {
  const b = parse('# A\n\n- [ ] one\n- [x] two\n\n> q\n\n```js\nx<1\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n---');
  assert.deepEqual(b.map((x) => x.t), ['h', 'list', 'quote', 'code', 'table', 'hr']);
  assert.deepEqual(b[1].items.map((i) => i.check), [false, true]);
  assert.equal(b[3].text, 'x<1');
});
test('links: only http, https and mailto become links; [[Title]] links a page', () => {
  const [p] = parse('[a](javascript:alert(1)) [b](https://x.y) [[Plans]]');
  assert.equal(p.kids.filter((k) => k.t === 'a').length, 1);
  assert.equal(p.kids.find((k) => k.t === 'a').href, 'https://x.y');
  assert.deepEqual(p.kids.find((k) => k.t === 'page'), { t: 'page', title: 'Plans' });
});
test('raw HTML stays text', () => {
  assert.deepEqual(parse('<img src=x onerror=1>'), [{ t: 'p', kids: ['<img src=x onerror=1>'] }]);
});
test('toggleCheck flips the n-th box only', () => {
  assert.equal(toggleCheck('- [ ] a\n- [ ] b', 1), '- [ ] a\n- [x] b');
});
```

- [ ] **Step 2: Run, see them fail** (`node --test tests/notebook-md.test.js`, module not found).
- [ ] **Step 3: Implement** `parse`, `render`, `toggleCheck`. In `render`, links get `rel="noopener noreferrer" target="_blank"`, and no link is fetched for a preview.
- [ ] **Step 4: Run, see them pass.**
- [ ] **Step 5: Commit**

```bash
git add web/notebook-md.js web/tests/notebook-md.test.js
git commit -m "den: notebook Markdown, parsed to blocks, drawn as DOM"
```

---

### Task 5: The notebook client

**Files:**
- Create: `web/notebook.js` (imports only `./notebook-core.js`)
- Modify: `web/den.js` (import `Notebook`; in `start()` set `this.notebook = new Notebook(this)` and `await this.notebook.load()`)
- Test: `web/tests/notebook.test.js` (an in-memory kv and a fake den implementing Task 2's routes as a `fetch` function)

**Interfaces:**
- Consumes: Task 3's exports; Task 2's routes; on the client: `kv`, `base`, `sessionToken.session`, `on(event, data)`.
- Produces: `class Notebook` with `constructor(client, { fetch = globalThis.fetch, flushMs = 2000 } = {})` and:
  - `load(): Promise<boolean>` (true when this device holds a notebook key, kv `nb:key`)
  - `create(): Promise<void>`, `recover(code: string): Promise<void>`, `adopt(nbKey: Uint8Array): Promise<void>` (moves this device's own pages into that notebook)
  - `index: Index`, `shelves(): Shelf[]`, `pages({ shelf?, tag?, binned? }): PageEntry[]`, `tags(): string[]`
  - `newShelf(name, parent = null): Promise<id>`, `renameShelf(id, name)`, `moveShelf(id, parent, order)`, `removeShelf(id)` (its pages and shelves move to its parent)
  - `newPage({ title = '', text = '', shelf = null, tags = [] }): Promise<id>`, `edit(id, { title?, text?, tags? })`, `move(id, shelf, order)`
  - `bin(id)`, `restore(id)`, `purge(now = Date.now())` (deletes on the den what has been binned more than 30 days)
  - `read(id): Promise<Page>`, `versions(id)`, `readVersion(id, n): Promise<Page>`, `restoreVersion(id, n)`
  - `search(q): { id, title, snippet }[]` (titles, text and tags held on this device)
  - `sync(): Promise<void>`, `flush(): Promise<void>`, `unsent(): number`
  - `deleteAll(): Promise<void>` (deletes every page and the index on the den)
  - events through `client.on('notebook', { what: 'changed' | 'unsent' | 'full' | 'quota' | 'conflict', id? })`
  - kv keys: `nb:key`, `nb:index`, `nb:page:<id>`, `nb:ver` ({id: version}), `nb:outbox` ([ids])

- [ ] **Step 1: Write the failing tests:**

```js
test('a page is kept on the device before the den hears of it')
// edit(), then before flush: kv nb:page:<id> holds the text and nb:outbox lists it.
test('flush sends the page and the index; a second device with the key reads both')
test('unsent changes survive a failing den')
// fake den answers 507, then goes offline (fetch throws): unsent() > 0, 'full' event,
// kv still holds the text; den healthy again → sync() → unsent() === 0, den holds the text.
test('a conflict keeps both texts')
// devices A and B share a key; both edit page p from version 1; A flushes first;
// B's flush gets 409 → p holds A's text, and a new page "<title> (copy from this device)" holds B's.
test('two devices changing the index at once merge, nothing lost')
// A adds shelf s, B adds page q, both from index version 1 → after both flush, each sees s and q.
test('bin, restore, and purge after 30 days')
test('versions: restoring version 1 writes it as the newest')
test('recover never makes a new notebook')
// recover(code of a key with no index on the den) rejects "No notebook on this den opens with that key."; load() stays false.
test('adopt moves this device\'s pages into the received notebook')
test('search finds words in titles, text and tags, case-insensitively')
test('deleteAll removes every item on the den')
```

Write each with the fake den's state asserted directly.

- [ ] **Step 2: Run, see them fail** (`node --test tests/notebook.test.js`).
- [ ] **Step 3: Implement `Notebook`.** Each change writes kv first, adds the id to `nb:outbox`, and schedules `flush()` after `flushMs`. On `pagehide` it flushes (from `DenClient.start`, beside the existing listener). `flush()` writes pages, then the index. A 409 on the index fetches, `mergeIndex`es and retries, up to 5 times. A 409 on a page goes to the conflict copy (Review Focus 3). 429 and 507 keep the outbox and emit `quota` / `full`. A thrown fetch keeps the outbox and emits `unsent`. `sync()` asks `/notes/versions` for the index and every page, and fetches what changed.
- [ ] **Step 4: Run, see them pass**, then `npm test` (den.test.js still passes).
- [ ] **Step 5: Commit**

```bash
git add web/notebook.js web/den.js web/tests/notebook.test.js
git commit -m "den: notebook client: local first, versions, bin, conflicts, recovery"
```

---

### Task 6: Linked devices get the notebook

**Files:**
- Modify: `web/den.js` (`useLink`, `onLink`)
- Test: `web/tests/notebook.test.js` (more cases), `web/tests/den.test.js` (a source assertion)

**Interfaces:**
- Consumes: `linkPair`, `linkSeal`, `linkOpen` (Task 3); `Notebook.adopt`, `Notebook.create` (Task 5).
- Produces, on the wire (inside MLS, as today):
  - `link-ask` gains `nb_pub` (b64 raw P-256) and `nb_tag = sha('den-link-nb|' + code + '|' + key + '|' + nb_pub)`. `tag` is unchanged, so older devices still link.
  - `link` gains `nb: { eph, iv, sealed }`, sent only when `nb_tag` checked out. The first device calls `notebook.create()` first if it has no notebook.

- [ ] **Step 1: Failing tests:**
  - in `notebook.test.js`, drive `onLink` on two `DenClient`-shaped stubs (only `notebook`, `me`, `send`, `claim` and `on`): B ends with A's key, and B's own pages are in A's index;
  - a `link-ask` whose `nb_tag` was made with another code gets no `nb` in the answer;
  - in `den.test.js`, the source still sends the unchanged `tag`, and `nb_pub` is bound by `den-link-nb|`.
- [ ] **Step 2: Run, see them fail.**
- [ ] **Step 3: Implement.** B keeps its `linkPair().priv` only in memory, beside `this.linkAsk`, and drops it with the ask.
- [ ] **Step 4: Run, see them pass** (`npm test`).
- [ ] **Step 5: Commit**

```bash
git add web/den.js web/tests/notebook.test.js web/tests/den.test.js
git commit -m "den: a linked device gets the notebook key, sealed to it"
```

---

### Task 7: The folder and the export

**Files:**
- Create: `web/notebook-folder.js`
- Test: `web/tests/notebook-folder.test.js`

**Interfaces:**
- Consumes: `Index`, `Page` (Task 3).
- Produces:
  - `layout(index: Index, pages: Map<id, Page>): Map<path: string, text: string>`. Binned pages are left out. Shelves are folders, nested. Each page is `<title>.md` with front matter `---\nid: <id>\ntags: [a, b]\nupdated: <ISO>\n---\n\n<text>`.
  - `zip(files: Map<path, string | Uint8Array>): Uint8Array` (stored, with CRC-32)
  - `class LiveFolder { constructor(kv), connect(): Promise<void> /* showDirectoryPicker, handle kept in kv nb:folder */, state(): Promise<'none'|'ok'|'reconnect'>, resume(): Promise<boolean>, write(files): Promise<void> }`. `write` writes only changed files (hashes kept in kv `nb:folder:written`). It removes an old path only when the file there still has the hash it wrote.

- [ ] **Step 1: Failing tests:**

```js
test('paths are safe and unique', () => {
  // titles '/etc/x', '..', 'a:b', '🙂 plan', 'Same', 'Same', 'x'.repeat(300), '' on one shelf
  // → no path segment is '', '.', '..'; none contains / \ : * ? " < > |; each ≤ 120 chars before '.md';
  //   'Same.md' and 'Same (2).md'; the empty title is 'Untitled.md'.
});
test('nested shelves are folders; front matter carries id, tags, updated');
test('zip: a reader sees the same files back');
// unzip with a 30-line reader in the test (stored entries) and compare; CRC-32 of 'abc' is 0x352441c2.
test('LiveFolder never removes a file someone changed');
// an in-memory FileSystemDirectoryHandle stand-in: write v1, change the file by hand, rename the page → the old file stays.
```

- [ ] **Step 2: Run, see them fail.**
- [ ] **Step 3: Implement.** A handle without `queryPermission` (OPFS) counts as granted.
- [ ] **Step 4: Run, see them pass.**
- [ ] **Step 5: Commit**

```bash
git add web/notebook-folder.js web/tests/notebook-folder.test.js
git commit -m "den: notebook as a folder of Markdown files, and as a zip"
```

---

### Task 8: The recovery key in a passkey

**Files:**
- Modify: `web/passkey.js`
- Test: `web/tests/passkey.test.js`

**Interfaces:**
- Produces: `saveNotebookKey(nbKey: Uint8Array, den: string, creds?)` (user id = `0x4e` + the 32 key bytes; name `Notebook key for <den>`), and `notebookKeyFromPasskey(creds?): Promise<Uint8Array>`.

- [ ] **Step 1: Failing tests** with the fake `creds` the file already uses:
  - the saved user id is 33 bytes starting `0x4e`;
  - `notebookKeyFromPasskey` given a pass passkey (32 bytes) rejects "That passkey holds a pass, not a notebook key.";
  - `passFromPasskey` given a notebook passkey rejects as it does today (length check).
- [ ] **Step 2: Run, see them fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, see them pass.**
- [ ] **Step 5: Commit**

```bash
git add web/passkey.js web/tests/passkey.test.js
git commit -m "den: notebook recovery key in a passkey"
```

---

### Task 9: The Notebook screen

**Files:**
- Create: `web/notebook-ui.js` (`mountNotebook(den, root, { phone })`)
- Modify: `web/index.html` (a "Notebook" tab between Chats and Settings, `data-screen="notebook"`; a "Notebook" button above `#rooms` on a desktop; `<section id="notebook" hidden>`)
- Modify: `web/den-ui.js` (`show('notebook')` and the Delete account dialog: the disclosure line plus an "Export" button that runs before deleting; `den.notebook.deleteAll()` before `den.deleteAccount()`)
- Modify: `web/den.css`, `web/build.sh`, `agent/build.sh` (copy `notebook.js`, `notebook-core.js`, `notebook-md.js`, `notebook-folder.js`, `notebook-ui.js`; the agent takes the first two)
- Create: `web/tests/notebook.e2e.mjs`
- Modify: `web/tests/den.test.js` (copy and disclosures)

**Interfaces:**
- Consumes: everything above; `ask()` and the "i" bubble helper already in `den-ui.js`.
- Produces the screen:
  - a shelf tree (drag to reorder or nest on a desktop; "Move to…" on a phone), tag chips, "Search", "New page", "New shelf", "Bin";
  - a page read as rendered Markdown, with checkboxes that tick (`toggleCheck`), "Edit" / "Done" (a textarea), "Tags", "Move to…", "Versions";
  - a status line: "Saved", "Saving…", "Kept on this device; not on the den yet" (with the reason for 429 or 507 behind an "i");
  - the recovery prompt the first time a page is written, also in Settings → "Recovery key": "Save to a passkey", "Show the code", with the disclosure inline;
  - with no notebook: "New page" and "Open with a recovery key";
  - "Keep a folder" / "Reconnect folder" where `showDirectoryPicker` exists, otherwise not shown; "Export" everywhere (a zip download named `notebook-<den name>-<YYYY-MM-DD>.zip`).

- [ ] **Step 1: Write the failing e2e** in `web/tests/notebook.e2e.mjs`. Copy `until`, `person` (without the media stubs) and `host` from `den.e2e.mjs`. An init script sets `showDirectoryPicker = () => navigator.storage.getDirectory()`. The checks, each an `ok(...)`:
  1. A enters by invite, opens Notebook, writes "Plans" with a checklist; the recovery prompt shows the disclosure.
  2. A types a line and reloads within 300 ms: the line is there.
  3. A makes shelf "Work", moves "Plans" onto it, tags it `q4`; the tag chip shows it.
  4. `host('IO.puts(Den.Notes.total() > 0)')` is `true`, and no row of `note_versions` contains "Plans" in the clear (`host` greps the bytes).
  5. A second device A2 is linked to A with the link code: its Notebook shows "Plans" on "Work".
  6. A fresh device A3 enters by another invite and uses "Open with a recovery key" with A's code: it shows "Plans".
  7. A bins "Plans"; it is in Bin; "Restore" brings it back on "Work".
  8. A edits twice; "Versions" lists 3; restoring the first brings back its text.
  9. "Keep a folder": the OPFS directory holds `Work/Plans.md` with `tags: [q4]`.
  10. "Export" downloads a zip holding `Work/Plans.md`.
  11. A opens Delete account: the dialog shows the notebook line; after deleting, `Den.Notes.total()` drops by A's items.
  12. The phone layout (390×844): the Notebook tab opens the shelf list, a page, and back.
  13. No page errors and no CSP refusals.
- [ ] **Step 2: Run, see it fail.**
  Run: `cd server && mix phx.server` (dev den, :4000), then `cd web && ./build.sh ../server/priv/page && node tests/notebook.e2e.mjs`
  Expected: FAIL at check 1 (no Notebook tab).
- [ ] **Step 3: Implement the screen.**
- [ ] **Step 4: Run, see it pass**: `node tests/notebook.e2e.mjs`, `node tests/den.e2e.mjs`, `npm test`.
- [ ] **Step 5: Commit**

```bash
git add web/notebook-ui.js web/index.html web/den-ui.js web/den.css web/build.sh agent/build.sh web/tests/notebook.e2e.mjs web/tests/den.test.js
git commit -m "den: the Notebook screen"
```

---

### Task 10: Say what it is and what the den sees

**Files:**
- Modify: `scripts/den/root/THREAT_MODEL.md` (a `## Notebook` section after `## Files`; lines in "What the operator can see" and "Retention")
- Modify: `scripts/den/root/README.md` (one paragraph under the features; `DEN_LIMITS` names)
- Modify: `apps/cave-den/docs/specs/2026-11-01-notebook.md` (Status: "part 1 built", date)

- [ ] **Step 1:** THREAT_MODEL says what the den sees, from the spec's "What the den sees": ids, sizes, version numbers, times, and which device writes or reads which item. That means linked devices reading the same items can be told to belong together. It also says what the den does not see, that notes are not under retention, and that a lost key with every device gone cannot be recovered.
- [ ] **Step 2:** README: what the Notebook is, its five limits with defaults, and that nothing expires.
- [ ] **Step 3:** `scripts/den/sync.sh` (dry run, no `--push`) succeeds and its tree holds the new files.
- [ ] **Step 4: Commit**

```bash
git add scripts/den/root/THREAT_MODEL.md scripts/den/root/README.md apps/cave-den/docs/specs/2026-11-01-notebook.md
git commit -m "den: notebook in the README and threat model"
```

Publishing (`sync.sh --push`) waits for the user.
