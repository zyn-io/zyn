# Zyn node RPC reference

Generated from `packages/zyn-sdk/src/rpc-methods.ts`, which a test checks against
`zynzapd/src/bin/zyn-object-node.rs`: every method the node serves and every request field it reads is
listed here, and nothing else. Regenerate with `node packages/zyn-sdk/scripts/gen-rpc-doc.ts`.

## Request and response

POST a JSON body to the node. The node reads request fields from the **top level** of the body, not from
`params`:

```json
{ "jsonrpc": "2.0", "id": "any-string", "method": "zyn_claims", "ids": "ab..,cd.." }
```

The answer is `{ "jsonrpc": "2.0", "id": <the id you sent>, "result": ... }` or
`{ "jsonrpc": "2.0", "id": ..., "error": { "code": -32600, "message": "..." } }`. Check the id; the SDK does.
A browser page should send the body as `text/plain` so the request needs no CORS preflight.
The node limits a request to 256 KiB and a connection to 15 seconds. A gateway in front may answer 429 or 503
before the chain sees the request; sending again is safe.

Amounts are 18-decimal fixed point ("WAD"); the node prints them as decimal strings of the raw integer, and the
SDK reads them as `bigint`. Hashes, accounts, assets and ids are 32-byte values in lower-case hex.

Methods not listed below are refused with an error that names what the chain does serve.

## Doors

| Door | Meaning |
|---|---|
| public | Anyone may call it. |
| holder | `zyn_submitSigned`: needs a frame signed by the account the intent acts for. |
| operator | Needs `ZYN_SUBMIT_TOKEN`. Apps never hold it. |
| forwarded | The node passes it on to another service on its host. |

## What the holder door refuses beyond the VM

These are inclusion rules, not consensus. `doorProblem` and the client check the first two before signing.

- A note ciphertext longer than 144 bytes.
- A frame valid for more than 1,440 epochs past the current one. Nap signs for 100; the SDK defaults to 100.
- More than 12 intents from one account in one epoch.
- Registrations and launches or curves that put nothing up draw on a free budget per epoch (32 in all, 4 per
  client); a first registration for an account with a deposit waiting has its own lane.
- A listing priced above 10^15 whole units; a registration that changes nothing.
- A replayed frame, or the same signed action sent again: "already applied".
- Whatever is open while the node has halted: it refuses every intent until an operator restarts it. Reads keep working.

## Methods

| Method | Door | SDK |
|---|---|---|
| [`zyn_status`](#zyn_status) | public | `client.status()` |
| [`zyn_anchors`](#zyn_anchors) | public |  |
| [`zyn_offers`](#zyn_offers) | public |  |
| [`zyn_items`](#zyn_items) | public |  |
| [`zyn_mintItem`](#zyn_mintitem) | operator token, not for apps |  |
| [`zyn_history`](#zyn_history) | public |  |
| [`zyn_curveStats`](#zyn_curvestats) | public |  |
| [`zyn_lendMarkets`](#zyn_lendmarkets) | public |  |
| [`zyn_lendPositions`](#zyn_lendpositions) | public |  |
| [`zyn_market`](#zyn_market) | public | `client.market()` |
| [`zyn_witnessProof`](#zyn_witnessproof) | public |  |
| [`zyn_witnessRoots`](#zyn_witnessroots) | public |  |
| [`zyn_viewingKey`](#zyn_viewingkey) | public | `client.viewingKey(account)` |
| [`zyn_saleAllow`](#zyn_saleallow) | public |  |
| [`zyn_saleCredit`](#zyn_salecredit) | public |  |
| [`zyn_dao`](#zyn_dao) | public |  |
| [`zyn_memberPass`](#zyn_memberpass) | public |  |
| [`zyn_tickets`](#zyn_tickets) | public |  |
| [`zyn_saleDraw`](#zyn_saledraw) | public |  |
| [`zyn_waiting`](#zyn_waiting) | public |  |
| [`zyn_bridged`](#zyn_bridged) | public |  |
| [`zyn_poolInfo`](#zyn_poolinfo) | forwarded to another service |  |
| [`zyn_poolLeaves`](#zyn_poolleaves) | forwarded to another service |  |
| [`zyn_poolRelay`](#zyn_poolrelay) | forwarded to another service |  |
| [`zyn_receiptInfo`](#zyn_receiptinfo) | forwarded to another service |  |
| [`zyn_receiptMint`](#zyn_receiptmint) | forwarded to another service |  |
| [`zyn_keyringGet`](#zyn_keyringget) | forwarded to another service |  |
| [`zyn_keyringPut`](#zyn_keyringput) | forwarded to another service |  |
| [`zyn_keyringDelete`](#zyn_keyringdelete) | forwarded to another service |  |
| [`zyn_bridgeReveal`](#zyn_bridgereveal) | public |  |
| [`zyn_depositWatch`](#zyn_depositwatch) | public |  |
| [`zyn_depositWatched`](#zyn_depositwatched) | operator token, not for apps |  |
| [`zyn_bridgeExits`](#zyn_bridgeexits) | operator token, not for apps |  |
| [`zyn_claims`](#zyn_claims) | public | `client.claims(ids)` |
| [`zyn_published`](#zyn_published) | public | `client.published()` |
| [`zyn_submit`](#zyn_submit) | operator token, not for apps |  |
| [`zyn_depositAddress`](#zyn_depositaddress) | public |  |
| [`zyn_resolveAddress`](#zyn_resolveaddress) | public |  |
| [`zyn_exitCommitment`](#zyn_exitcommitment) | public |  |
| [`zyn_exitReveal`](#zyn_exitreveal) | public |  |
| [`zyn_program`](#zyn_program) | public | `new Programs(client).get(address)` |
| [`zyn_code`](#zyn_code) | public | `new Programs(client).code(hash)` |
| [`zyn_programTerms`](#zyn_programterms) | public | `new Programs(client).terms()` |
| [`zyn_view`](#zyn_view) | public | `new Programs(client).view(address, input)` |
| [`zyn_programEvents`](#zyn_programevents) | public | `new Programs(client).events(address)` |
| [`zyn_paySchedules`](#zyn_payschedules) | public |  |
| [`zyn_payPayments`](#zyn_paypayments) | public |  |
| [`zyn_payByPayer`](#zyn_paybypayer) | public |  |
| [`zyn_payIntake`](#zyn_payintake) | public |  |
| [`zyn_payIntakeStatus`](#zyn_payintakestatus) | public |  |
| [`zyn_submitSigned`](#zyn_submitsigned) | holder (signed frame) | `client.submit(signer, op)` |

### zyn_status

Chain id, epoch, sequence, counts, reconciliation, anchoring and the state root.

Door: public.

No request fields.

Result: Object: `chain`, `epoch`, `seq`, `accounts`, `commitments`, `live`, `nullifiers`, `reconciled`, `offers`, `exits`, `anchored_epoch`, `anchored_height`, `anchor_txid`, `issued`, `deposits_credited`, `owed_zatoshi`, `synced_to`, `sync_target`, `sync_error`, `state_root`, `anchoring`.

### zyn_anchors

The last ten epoch-to-Zcash anchors: whether roots are still landing.

Door: public.

No request fields.

Result: List of `{ epoch, height, txid, root }`.

### zyn_offers

Resting listings. The seller is not named.

Door: public.

No request fields.

Result: Object `{ total, offers }`; each offer `{ item, asset, collection, serial, price_asset, price, price_raw, fee_raw, pay_raw, nullifier, expires_at_epoch }` (first 1000).

### zyn_items

Which collection and serial each item asset is.

Door: public.

| Field | Meaning |
|---|---|
| `assets` | Comma-separated 32-byte hex ids, at most 512. |

Result: List of `{ asset, collection, serial }` for the ones that are items.

### zyn_mintItem

The primary sale's delivery: mint one item to a buyer, sealed to the viewing key they registered.

Door: operator token, not for apps.

| Field | Meaning |
|---|---|
| `token` | The operator token. |
| `collection` | 32-byte hex. |
| `owner` | 32-byte hex account. |
| `serial` | Decimal serial. |

Result: Object `{ receipts, receipts_json }` (see `zyn_submitSigned`).

### zyn_history

A launchpad token's price points, for its chart and fill feed.

Door: public.

| Field | Meaning |
|---|---|
| `token` | The token's 64-hex address (required). |
| `since` | Only points after this (decimal, default 0). |

Result: List of price points (at most 5000).

### zyn_curveStats

Per curve token: first seen, last moved, price an hour and a day ago, a day's volume. Cached ten seconds.

Door: public.

No request fields.

Result: List of per-token objects.

### zyn_lendMarkets

Zyn Lend: pools, rates, posted prices and open auction lots, as of the last seal.

Door: public.

No request fields.

Result: Object of public lending figures. Errors until the node has sealed once.

### zyn_lendPositions

Lending positions by id. An id is `lendSource(owner, nonce)`, which only its owner can derive.

Door: public.

| Field | Meaning |
|---|---|
| `ids` | Comma-separated 32-byte hex ids, at most 240. |

Result: List of position rows.

### zyn_market

Pools (reserves, shares, fee), curves, launches, sales, fees: the market's public face.

Door: public.

No request fields.

Result: Object; fields include `pools`, `fees` (`fees.bridge_bps`). The shape is the node's and grows.

### zyn_witnessProof

A lock proof for a witness-locked note, from the last snapshot. Answers only a caller who names the note's full opening.

Door: public.

| Field | Meaning |
|---|---|
| `asset` | 32-byte hex. |
| `owner` | 32-byte hex account. |
| `nonce` | The note's nonce, 32-byte hex. |
| `amount` | Base units, decimal string. |

Result: The lock proof object (Nap's offline payments read it).

### zyn_witnessRoots

The recent snapshot roots, oldest first: what a recipient holds to check a lock proof offline.

Door: public.

No request fields.

Result: `{ epoch, active, roots: [{ epoch, root }] }`. `active` is false where witnessed notes are not on.

### zyn_viewingKey

Where to pay an account: the viewing key it registered.

Door: public.

| Field | Meaning |
|---|---|
| `account` | 32-byte hex account id. |

Result: `{ viewing }` (32-byte hex). Error if the account has not registered.

### zyn_saleAllow

An account's place on a gated sale's list, by its blinded key, and tickets bought so far.

Door: public.

| Field | Meaning |
|---|---|
| `collection` | 32-byte hex. |
| `key` | `saleAllowKey(collection, account)`, 32-byte hex. |

Result: Object with the listing and count.

### zyn_saleCredit

Sale credit (§182) by blinded keys only the wallet can derive.

Door: public.

| Field | Meaning |
|---|---|
| `collection` | 32-byte hex. |
| `key` | The credit key. |
| `pending` | Pending keys, comma-separated, at most 64. |

Result: Object with the credit held and pending.

### zyn_dao

A collection's DAO: terms, treasury, live passes, proposals and tallies.

Door: public.

| Field | Meaning |
|---|---|
| `collection` | 32-byte hex. |

Result: Object.

### zyn_memberPass

Whether a pass hash is a live member pass.

Door: public.

| Field | Meaning |
|---|---|
| `collection` | 32-byte hex. |
| `pass` | The pass hash, 32-byte hex. |

Result: Object with the answer.

### zyn_tickets

A sale's tickets: by `collection` all of them in draw order (ids only); by `ids` just those.

Door: public.

| Field | Meaning |
|---|---|
| `collection` | 32-byte hex (all tickets). |
| `ids` | Comma-separated 32-byte hex ids, at most 512. |

Result: List of `{ ticket, collection, index, epoch, claimed }`.

### zyn_saleDraw

The posted draw and open-mint order as written beside the chain. Convenience only: check it against the posted roots.

Door: public.

| Field | Meaning |
|---|---|
| `collection` | 32-byte hex. |
| `kind` | Which file. |

Result: The file's JSON.

### zyn_waiting

Committed deposits waiting to be claimed, by key.

Door: public.

| Field | Meaning |
|---|---|
| `ids` | Comma-separated 32-byte hex ids, at most 512. |

Result: List of `{ key, asset, amount }`.

### zyn_bridged

Assets bridged from other chains beside ZEC: what each is, from public facts.

Door: public.

No request fields.

Result: List of `{ asset, network, origin, decimals, issued }`.

### zyn_poolInfo

The private channel relayers' pool info, forwarded as it came.

Door: forwarded to another service.

| Field | Meaning |
|---|---|
| `chain` | `eip155:<id>` for an EVM chain; omitted for Solana. |

Result: The relayer's answer.

### zyn_poolLeaves

The private channel pools' notes, forwarded.

Door: forwarded to another service.

| Field | Meaning |
|---|---|
| `chain` | As `zyn_poolInfo`. |

Result: The relayer's answer.

### zyn_poolRelay

A spend relayed so no wallet of the holder's pays for it, forwarded.

Door: forwarded to another service.

| Field | Meaning |
|---|---|
| `chain` | As `zyn_poolInfo`. |

Result: The relayer's answer.

### zyn_receiptInfo

Deposit receipts service, forwarded.

Door: forwarded to another service.

No request fields.

Result: The service's answer.

### zyn_receiptMint

Deposit receipts service, forwarded.

Door: forwarded to another service.

No request fields.

Result: The service's answer.

### zyn_keyringGet

The keyring (an account's key sealed for each linked wallet), forwarded.

Door: forwarded to another service.

No request fields.

Result: The service's answer.

### zyn_keyringPut

The keyring, forwarded.

Door: forwarded to another service.

No request fields.

Result: The service's answer.

### zyn_keyringDelete

The keyring, forwarded.

Door: forwarded to another service.

No request fields.

Result: The service's answer.

### zyn_bridgeReveal

A holder says where their exit of a bridged asset goes: `keccak(address || salt)` must equal what their withdrawal committed to, or nothing is written.

Door: public.

| Field | Meaning |
|---|---|
| `address` | Destination address on the other chain. |
| `asset` | 32-byte hex bridged asset. |
| `salt` | The holder's salt, hex. |

Result: Object.

### zyn_depositWatch

Register a deposit code for a bridge to watch. A code names no account. Bounded, remembered on disk.

Door: public.

| Field | Meaning |
|---|---|
| `commitment` | The deposit commitment, 32-byte hex. |
| `network` | Network name. |

Result: Object.

### zyn_depositWatched

The deposit codes a bridge should watch.

Door: operator token, not for apps.

| Field | Meaning |
|---|---|
| `token` | The operator token. |
| `network` | Network name. |

Result: List.

### zyn_bridgeExits

The unpaid exits of one bridged asset, with where each goes when its holder has said.

Door: operator token, not for apps.

| Field | Meaning |
|---|---|
| `token` | The operator token. |
| `asset` | 32-byte hex. |

Result: List.

### zyn_claims

What the ledger owes, by claim id. Ids derive from a nonce only the owner holds: there is no "claims for this account".

Door: public.

| Field | Meaning |
|---|---|
| `ids` | Comma-separated 32-byte hex ids, at most 256. |

Result: List of `{ id, asset, amount }` (amount a decimal string in WAD units) for the ids that exist.

### zyn_published

Everything a wallet needs to rebuild itself: every published note and every nullifier.

Door: public.

No request fields.

Result: `{ outputs: [{ commitment, epk, ciphertext }], nullifiers: [...] }`, all hex.

### zyn_submit

Apply an intent as the operator's. For devnet consoles and bridges; closed to apps. On mainnet it issues nothing.

Door: operator token, not for apps.

| Field | Meaning |
|---|---|
| `token` | The operator token. |
| `intent` | The intent as `encodeOp` / `encode_intent` produced it, hex. |

Result: Object `{ receipts, receipts_json }` (see `zyn_submitSigned`).

### zyn_depositAddress

Where to send Zcash so it becomes an object for this account. One address per account; no memo.

Door: public.

| Field | Meaning |
|---|---|
| `account` | 32-byte hex account id. |

Result: `{ address, registered, note }`.

### zyn_resolveAddress

Which Zyn account a deposit address belongs to, if the vault handed it out.

Door: public.

| Field | Meaning |
|---|---|
| `address` | A Zcash address. |

Result: `{ account }`.

### zyn_exitCommitment

The commitment a withdrawal names for an address and a salt (a pure function).

Door: public.

| Field | Meaning |
|---|---|
| `address` | A Zcash address. |
| `salt` | Salt, hex. |

Result: `{ destination }`.

### zyn_exitReveal

Alias of `zyn_exitCommitment`.

Door: public.

| Field | Meaning |
|---|---|
| `address` | A Zcash address. |
| `salt` | Salt, hex. |

Result: `{ destination }`.

### zyn_program

A program's public record: its code, the `program` a call into it names, whether its code can change, storage bought and used, balances and the assets it issues. No account is named.

Door: public.

| Field | Meaning |
|---|---|
| `program` | The program's address, 32-byte hex. |

Result: `{ program, code, call_program, upgradable, created_by_program, allowance, used, entries, balances: [{ asset, amount }], issued: [{ asset, tag, supply }] }`, or null. The admin is an account and is not named; `upgradable` says whether one exists.

### zyn_code

Uploaded code by its id, so anyone can check what a program runs.

Door: public.

| Field | Meaning |
|---|---|
| `code` | The code id (`codeHash`), 32-byte hex. |

Result: `{ code, size, bytes }` (bytes hex), or null.

### zyn_programTerms

What deploying costs on this chain, and the limits. Null where programs are closed.

Door: public.

No request fields.

Result: `{ fee_asset, byte_price, cycle_price, max_cycles, program_overhead, entry_overhead, max_code, max_input, deploy_program, fund_program, admin_program }`, or null. A call pays `max_cycles × cycle_price` up front and gets the unused part back.

### zyn_view

Run a program read-only: nothing it does is kept, and writes, payments and events refuse. Nobody signed it, so the program's caller and origin are the zero account.

Door: public.

| Field | Meaning |
|---|---|
| `program` | The program's address, 32-byte hex. |
| `input` | Input bytes, hex (default empty). |
| `max_cycles` | Cycle budget, decimal (default and most 10,000,000). |

Result: `{ output, cycles }` (output hex), or `{ failed: { program, code, message } }`.

### zyn_programEvents

Events a program emitted, oldest first, from the node's index (derived from receipts; the journal holds the whole history).

Door: public.

| Field | Meaning |
|---|---|
| `program` | The program's address, 32-byte hex. |
| `after_seq` | Only events of intents after this sequence number (default 0). |
| `topic` | Only this topic, 32-byte hex. |
| `limit` | At most this many (default 100, most 500). |

Result: `{ events: [{ seq, epoch, program, topic, data }] }` (hex).

### zyn_paySchedules

Zyn Pay schedules by id. A schedule id derives from the payer and a nonce only the payer holds, so only the payer and whoever they gave it to can ask. The payer is never in the answer.

Door: public.

| Field | Meaning |
|---|---|
| `ids` | Schedule ids, comma-separated 32-byte hex (at most 256). |

Result: `[{ id, payee, asset, amount, every: { unit, count }, index, remaining, pot, reference, state }]` for the ids that exist (amounts raw WAD integers).

### zyn_payPayments

Zyn Pay payments by id, as for `zyn_paySchedules`.

Door: public.

| Field | Meaning |
|---|---|
| `ids` | Payment ids, comma-separated 32-byte hex (at most 256). |

Result: `[{ id, payee, asset, amount, at, fee, reference, refunded, refunds }]` for the ids that exist.

### zyn_payByPayer

The public locks and vesting grants a payer made, newest first: how the holder of a stop key finds their grants again. A private schedule is never listed.

Door: public.

| Field | Meaning |
|---|---|
| `payer` | The payer account, 32-byte hex. |

Result: `{ ids }`, schedule ids as hex.

### zyn_payIntake

A lock or vesting grant funded from any Zcash wallet (scheduled ZEC). The request names `amount` (zatoshi per release), `every` (`days:N` or `months:N`), `first_due` (unix seconds), `periods`, `payout` and `refund` (Zcash addresses), `stop` (`payer` or `nobody`) and, with `stop` `payer`, `payer` (32-byte hex); the node commits to both destinations with fresh salts and answers the intake's own deposit address. ZEC sent there funds the schedule. Only where the node custodies a vault and runs its deposit bridge and exit settler.

Door: public.

No request fields.

Result: `{ intake, address, payout }`: the intake id, the Zcash address to pay, and the payout destination as committed.

### zyn_payIntakeStatus

Where an intake stands, for its page: waiting for the payment, scheduled, or sent back to the refund address. It never says an address, a commitment or an amount, and an unknown id reads as waiting.

Door: public.

| Field | Meaning |
|---|---|
| `intake` | The intake id, 32-byte hex. |

Result: `{ state: "waiting" | "kept" | "scheduled" | "returned", paid? }` (`kept`: a deposit the ledger kept whole; `paid` with `returned`).

### zyn_submitSigned

The holders' door. A frame is a signed envelope around one intent; the node checks chain, program, expiry, signatures and entitlement, then applies it.

Door: holder (signed frame).

| Field | Meaning |
|---|---|
| `frame` | The signed frame, hex (`signFrame`). |

Result: `{ receipts_json, receipts }`. `receipts_json` is `{ version: 1, items }`: each item's `type` is the receipt variant, its other keys the Rust field names (ids as hex, amounts as raw WAD integers in decimal strings; `Refused` has `reason`, `Sealed` has `checkpoint`); read it with `receiptsOf`. `receipts` is the deprecated `Debug` text of the same receipts (`parseReceipts`), kept for older clients. The frame can be accepted and the intent refused: look for a `Refused` item.
