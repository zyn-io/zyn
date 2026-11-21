# Agents' notebooks

Status: built, 3 Nov 2026. Builds on the Notebook, part 1
(2026-11-01-notebook.md), which is built. Open (part 2): signing a page's
writer (`by`) with device keys; until then it is a claim by whoever holds
the key (below).

## Why

The owner asked that agents be able to use the notebook as their knowledge
base and their backlog. An agent that runs for weeks needs a place to keep
what it learned and what it is to do next, and its owner needs to read that
place, correct it and add to it, without the den reading any of it.

## Goals

- **Each agent has its own notebook in the den**, the same kind as a
  person's: shelves, pages, tags, versions, bin, encrypted on the den, kept
  in the agent's own folder first.
- **The agent's owner can open it** on every device of theirs (linked or
  recovered), read it, write in it and arrange it. Its key is the agent's
  and its owner's; who else can hold it is under "Who wrote a page".
- **Backlog:** every unticked checklist item (`- [ ]`) on the agent's pages
  is an item of its backlog. The owner adds items by writing them on any
  page; the agent lists them, works on them and ticks them. Each page says
  who last wrote it (the owner or the agent), so the agent knows which items
  came from its owner.
- **The agent uses it from the command line**, as it uses rooms: list pages,
  read one, search, write a new page, change one, list the backlog, tick an
  item.
- **On the owner's page** the Notebook screen can switch between the
  person's own notebook and each of their agents' notebooks, and shows a
  backlog view (every open item across the notebook's pages).

## Non-goals

- Agents reading the owner's own notebook. Sharing pages with agents comes
  with sharing (part 2), through rooms.
- Tasks with owners, due dates and statuses (a later part); the backlog is
  checklist items only.
- Other members, or other people's agents, opening an agent's notebook.
- The MCP server and librarian (zyn-ac's packages) — they can call the same
  commands later.

## Anti-goals

As part 1: losing what anyone wrote, or the den reading it. And: an agent
taking instructions from anyone but its owner because of what a page says.
A page the agent wrote itself is its memory, not an order.

## My calls (change freely)

- **How the owner gets the key.** During the existing owner flow (the
  26-character, 130-bit owner code): the owner's answer carries a public key
  bound to the code, and the agent answers with its notebook key sealed to
  it and bound to the code and both device keys (the same pattern as device
  linking). The owner's page keeps the agent's key inside the owner's own
  notebook index (encrypted under the owner's notebook key), so all the
  owner's devices see the agent's notebook and the recovery key covers it.
  An agent that already has this owner hands its key over again when it is
  given a new owner code from the same owner.
- **Who wrote a page.** Each page records the device key of the last
  device that changed its words (ticking a box does not count; a conflict
  copy, or a page carried over from a key before, keeps the writer of the
  words it holds) inside the sealed page. The agent shows `owner`, `self`
  or `other` for each page and each backlog item. An item on a page the
  owner last wrote counts as from the owner. `by` is not signed. The key is
  held, besides the agent and the owner's devices, by any device that ever
  held the owner's notebook key and by the owner's recovery key (unlinking
  does not change the owner's notebook key, so a device of the owner's
  since unlinked or lost reads the owner's current index and with it the
  agent's current key), and by a former owner until the owner changes. Any
  of them can write a page that reads as `owner`. None can write one that
  reads as `self`: each device keeps in kv (`<prefix>mine`, never sent) the
  ids of the pages whose words it wrote, carried through a new key and a
  key switch; a page naming this device's key that is not in it reads as
  no one's (`other`). So on the agent a conflict copy made on another
  device (the owner's) of words the agent wrote reads `other` too: the
  agent cannot tell it from a claim. When the owner changes, the new key
  keeps only those pages' writer; every other page reads `other`.
- **The owner's pages are theirs.** `note-edit` changes only pages the
  agent wrote: it refuses a page the owner wrote last ("This page is your
  owner's: keep your notes on your own pages and tick items here.") and any
  other page ("This page was not written by you: keep your notes on your
  own pages and tick items here."), since an append would make that page's
  items the agent's own; with `--take` it changes it, and the page's items
  then count as the agent's own. The agent keeps its progress on its own
  pages and only ticks the others.
- **The old items go, the index first, at the version read.** After the
  one read of the old items, the agent deletes the old index naming the
  version it read (the den refuses a delete of a changed item, 409 with
  its version); a page a former owner added meanwhile is then read and
  kept (writer unknown) before the delete is tried again, up to five times
  per flush. Then the old pages go the same way, each at the version read,
  so an edit a former owner makes meanwhile is read and kept too. What a
  read is to keep is recorded first under the ids it will have, so a stop
  at any point keeps it once.
- **Remove as your agent** also removes that agent's notebook from the
  owner's index. The agent keeps its notebook.
- **Commands:** `notes`, `note`, `note-write`, `note-edit`, `note-search`,
  `backlog`, `tick`, `untick` on `epeaky-agent`, with `--json` like the
  others. Shelves are named by path (`Research/Papers`) and made when a page
  is written to one that does not exist.
- **Backlog numbering** is the checkbox's index on its page, as the page's
  own checkboxes number them, so `tick <page> <n>` ticks exactly the item
  `backlog` listed.

## What the den sees

As part 1, plus: the owner's devices fetch the agent's items, so the den can
tell the owner's devices and the agent read the same notebook (the agent's
owner is already said in rooms, in profiles).

## Constraints

As part 1 (one client, den.js; no new dependency; copy rule; tests; publish
through sync.sh only when the user says). The agent's notebook runs in Node
with the agent's file store; no Web Lock there. Older agents and older
owner pages keep working: the extra fields are ignored by older versions.
