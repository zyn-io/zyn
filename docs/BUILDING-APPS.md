# Building on Zyn

Zyn is an application execution layer built for Zcash. This page is for two kinds of builder: someone writing a
front end or service against the chain that runs today, and someone adding a rule to the VM itself.

What it is not, today: there is no way to deploy your own program to mainnet or testnet, and no Zcash smart contracts.
Their rules are compiled into the node by the Zyn team. Programs (rv32im code anyone deploys) are built and run on the
devnet chain 7: `docs/PROGRAMS.md`. They are off on 26460 and 212 until an activation epoch is set.

## Trust model, two lines

Zyn is operator-sequenced: one sequencer orders intents, with no fraud or validity proofs, and Zcash records deposits,
withdrawals and anchors without validating Zyn state. Bridged ZEC is backed by a threshold vault the Zyn team operates.
The full statement is the top of `README.md`; an app built on Zyn inherits it.

## Concepts

- **Object ledger.** Value is held as notes (commitment, owner, amount, asset), not balances. The chain stores
  commitments and nullifiers and nothing that says who owns what. A holder's balance is computed on their side:
  fetch `zyn_published`, open each note with the viewing key, drop the ones whose nullifier appeared
  (`scan` in the SDK). There is no signed-read RPC; a stranger cannot look a balance up because nothing on the
  chain contains one.
- **Account.** `accountOf(ed25519 public key)`, a hash of scheme tag and key. An account exists as soon as
  something is deposited to it. `Register` publishes the viewing key others pay to.
- **Intent.** One `objectvm::Op`, encoded canonically (`encodeOp`). The SDK builds every user-facing one
  (`build.Swap`, `build.Claim`, `build.LendSupply`, ...). Operator-only ops are not buildable.
- **Frame.** What the holder door takes: magic, chain, program id, expiry epoch, one credential, the intent.
  The signature covers `zyn.auth.v1 || scheme || chain || vm_id || valid_until_epoch || len || intent` (SPEC S12), so
  it does not travel to another chain, another VM version, or past its expiry. Expiry is in epochs, not time.
- **Entitlement.** The node refuses an intent unless the account it acts for (`authorities(op)`) signed it (S14).
  The SDK checks this before signing.
- **Notes you spend.** An intent that spends lists inputs `(commitment, nullifier)` and creates outputs
  `(note, sealed note)`. Change goes back to yourself. `fund` picks inputs and makes the change note.
- **Batches and claims.** Swaps, curve trades, liquidity and sale orders are escrowed now and priced at the epoch
  seal. What you are owed arrives as a **claim** whose id derives from a nonce only you hold
  (`claimId(orderId(account, nonce), k)`). The nonce is the receipt: derive it from your key and a counter
  (`deriveNonce`) so a restored wallet can find its claims. Redeem claims with `Claim`.
- **Receipts.** The node answers a transition with `receipts_json` (`{ version: 1, items }`: each item's `type` is
  the receipt variant, its keys the Rust field names, ids hex, amounts raw WAD integers as decimal strings) and, for
  older clients, `receipts`, the deprecated Rust `Debug` text of the same list. `receiptsOf(result)` reads the JSON and
  falls back to the text. A frame can be accepted while the VM refuses the intent: that is a `Refused` receipt, thrown
  as `ZynRejected` by `client.submit`.
- **typed_intent (S13).** objectvm renders every op as named, typed fields (`objectvm/src/typed.rs`): the signing
  account, `program`, every field in wire order, amounts as `Amount { asset, amount, decimals }` (or `Units` when a
  named object fixes the asset), notes created as `Note { owner, value }`, then `intentHash`. A created note's nonce
  and sealed copy are the only parts left out; `intentHash` binds them. `typedIntent(op | bytes)` reproduces it from
  the bytes; `describeOp(op, { me, name, official, validUntilEpoch })` turns it into structured rows for an approval screen: text parts and id parts `{ id, you, official, name }`. Draw the official badge as its own element from `official` (only exact addresses in the official set, DECISIONS §66.16), never from `name`, which anyone can choose; `name` has passed `safeName` (NFKC, then ASCII letters, digits, spaces and `._-` only, else no name). `rowText`/`describeText` give the text form: id and badge first, the label last and quoted;
  `client.submit(signer, op, { review })` shows them before signing. Ed25519 frames sign the encoding, so this is
  display; an EVM wallet signs the EIP-712 digest of the rendering (`evmDigest`), which on 26460 and 212 stays the
  opaque `OpaqueIntent` until the chain's activation epoch (`typedFrom`).

## The SDK: `packages/zyn-sdk`

TypeScript, no framework, ES modules; runs in Node 22.18+ and browsers. Dependencies: `@noble/curves`, `@noble/ciphers`,
`@noble/hashes`. Not published to npm yet; use it from the repo.

```ts
import { ZynClient, RawKeySigner, build, scan, fund, viewingKey, viewingSecret, nullifierKey, hex } from '@zyn/sdk';

const client = new ZynClient({ url: 'http://127.0.0.1:8399', chain: 212 });   // chain is required
const signer = new RawKeySigner(secret);                                        // 32-byte Ed25519 secret
await client.submit(signer, build.Register({ account: signer.account, viewing: viewingKey(secret) }));
```

### Client

| Call | Does |
|---|---|
| `new ZynClient({ url, chain, timeoutMs?, validityEpochs?, maxEpochJump?, epochCeiling?, trustedAnchor?, checkpoint?, trustFirstEpoch?, epochSeconds?, epochSlack?, fetch? })` | `chain` is required. It is what gets signed; the node is never asked which chain to sign for. The node's epoch is bounded by the checkpoint shipped for 26460 and 212 (`EPOCH_CHECKPOINTS`) and the clock; `checkpoint` can only tighten that. For any other chain `submit` needs `checkpoint`, `trustedAnchor` or `epochCeiling`, or `trustFirstEpoch: true` on a local devnet. |
| `call(method, fields)` | One JSON-RPC call; fields go at the top level (see `docs/RPC.md`). |
| `status()` | `zyn_status`, checked: same chain, integer epoch, no implausible epoch jump. |
| `market()`, `published()`, `claims(ids)`, `viewingKey(account)` | Public reads, validated; malformed rows are a `ZynProtocolError`. |
| `submit(signer, op, { throwOnRefusal?, validUntilEpoch? })` | Checks the door's limits, signs for the configured chain, posts `zyn_submitSigned`, parses receipts. The window counts from the highest epoch seen (default 100, at most 1,440). |
| `submitFrame(frame)` | Submit a frame you signed elsewhere. |
| `waitForClaims(ids, { timeoutMs, intervalMs })` | Poll until an order's claims exist. |

Errors: `ZynInputError` (you passed something it will not encode), `ZynTransportError` (`mayHaveApplied` is true when a
write timed out: check before resending), `ZynRpcError` (the node refused the request), `ZynProtocolError` (the node
answered something malformed), `ZynRejected` (the VM refused the intent; `.reason`).

### Building and encoding

`build.<Op>(fields)` returns a typed object and encodes it once, so a bad field throws at build time. `encodeOp(op)` is
`ObjectVm::encode_intent`. `program` defaults to the rule objectvm requires for that op. Amounts are `bigint` in 18-decimal
fixed point: `parseAmount('1.5')`, `formatAmount(n)`. Ids: `poolId`, `lpAsset`, `orderId`, `claimId`, `tokenOf`,
`itemAsset`, `lendSource`, `bridgedAsset`. `quoteAlone` and `withSlippage` preview a pool swap.

### Signing

`signingPayload(envelope, op)` is the exact bytes signed; `signFrame(signer, envelope, op)` makes the frame.
`signFrameBytes(signer, envelope, bytes)` signs an intent already encoded (`encodeOp`): show `typedIntent(bytes)` and sign
those same bytes, as `client.submit` does, so nothing changes between review and signature. A `Signer` is
`{ publicKey(), sign(payload) }`. `RawKeySigner` is for tests, scripts and servers that own the key.

**Nap Connect is not a signer.** It does not sign payloads for a site. A site asks Nap to do something
(`zyn_swap`, `zyn_lendSupply`, ...); Nap builds the intent from its own view of the chain, shows the holder a card it draws,
signs and submits. Use `NapConnect` for a holder's keys and `RawKeySigner` for yours. An app that needs the holder's signature on
a payload it built cannot have it today.

### Holder keys and notes

`viewingKey`, `viewingSecret`, `nullifierKey` (from a seed), `sealNote`, `openNote`, `scan(published, keys)`,
`fund(keys, held, asset, amount)`, `selfNote`, `deriveNonce`. These are held to Rust by the same fixture as intents.

### Receipts

`receiptsOf(result)` returns `{ variant, fields }[]` from `receipts_json` (`parseReceiptsJson`), or from the deprecated
`Debug` text (`parseReceipts`) when a node sends no JSON. Both give the same objects: ids as hex strings, amounts as
`bigint` WAD, `Refused`'s reason and `Sealed`'s checkpoint as field `0`. `refusals(receipts)`, `assertAccepted(receipts)`,
`RECEIPT_VARIANTS`, `RECEIPT_V1` (each variant's keys).

### What the holder approves

`typedIntent`, `describe`, `describeOp`, `describeText`, `rowText`, `safeName`, `opaqueIntent`, `signedRendering(chain, epoch, op)`, `evmDigest`,
`encodeType`, `hashStruct`. Field names are part of signatures already given: they change only with a new rendering
version and activation epoch.

### Safety rules the client enforces

- It signs only for the chain you configured, and refuses a node that reports another.
- It does not trust the node's epoch. Epochs are bounded by wall-clock time: the first epoch accepted (or your
  `trustedAnchor`, an epoch plus the time it was true) plus the time elapsed over `epochSeconds` (default 10, the node's
  `ZYN_EPOCH_SECS` default) plus `epochSlack` (default 2,000, for epochs sealed early by bursts of intents), and never above
  `epochCeiling`. A node that steps its epoch up on every reading is refused, not followed. Validity counts from the highest
  epoch seen but is capped by that ceiling; you can pass `validUntilEpoch` yourself within ceiling plus the door's
  1,440-epoch window. The very first reading is trusted unless you give an anchor or ceiling: with neither, a lying node
  can still choose the first epoch, but the signed window is at most 1,440 epochs and the chain id is never the node's.
- It refuses what the door would refuse (ciphertext over 144 bytes, listing price over the cap) before signing.

## Run it locally

```
bash packages/zyn-sdk/scripts/quickstart.sh
```

Builds `zyn-object-node` and `zyn-devnet`, starts a node on `127.0.0.1` (chain 212, anchoring off, 3-second epochs, a
fresh operator token), then `examples/quickstart.ts` registers two accounts, credits them with `zyn-devnet credit`, opens a
pool, swaps, reads the receipt, waits for the claim and redeems it. It refuses any node that is not on this machine.

## An app template

`packages/zyn-sdk/template/` is a static page: load pools through the SDK, connect Nap, swap through Nap.
`npm run build:template` (in `packages/zyn-sdk`) bundles it to `template/dist/app.js`; serve the folder with any static server.
`template/nap-connect.js` is a verbatim copy of `apps/nap-connect/nap-connect.js` (that file is meant to be copied).

## Testing your app

```
cd packages/zyn-sdk && npm test            # node --test: vectors, receipts, client against a fake node, doc drift
cargo test -p zynzapd --test sdk_vectors   # Rust side of the same vectors
```

Two fixtures hold the SDK to Rust: `apps/nap-web/tests/object-vectors.json` (printed by `zyn-object-vectors`, pinned by
`object_vectors_are_pinned`) and `packages/zyn-sdk/test/fixtures/{rust-extra,ts-ops}.json`. `ZYN_SDK_REGEN=1` rewrites them
when a change is intended.

## Adding a rule to objectvm today (compiled-in)

A rule is a variant of `Op` in `objectvm/src/lib.rs`, run by the node. It changes consensus, so it ships by the Zyn team in a
node release. The steps, in order:

1. **Name the program.** Add `pub fn my_rule() -> ProgramId { named(b"my-rule") }` to `zyn-vm/src/program.rs`
   and its test. A named id is a hash of the name; do not rename one.
2. **Add the variant** to `Op`, and `Receipt` variants for what it reports.
3. **Encode and decode it** in `encode_intent` and `decode_intent`: a fresh tag byte, fields length-prefixed where
   variable. Decoding is parsing untrusted input: no panics (S10), bound every count.
4. **Declare who must sign** in `intent_authorities`. An op with no entry is unsignable by a user (S14).
   List retired nullifiers and created notes in `retired()` / `created()` if it moves notes.
5. **Apply it** in `apply`: check the program id, validate, move value. Every batch must balance (S11): the invariant
   check runs at the end of `apply_batch`, so a slip that mints money fails there.
6. **Gate it.** Anything that changes how existing intents apply is behind a per-chain activation const, `u64::MAX`
   until chosen, like `MAINNET_HARDENING_FROM` / `fair_batches_from(chain_id)`. Keep the old behaviour for earlier
   epochs and test that replaying an old journal gives the same roots.
7. **Name it at the node.** `issues_on_its_word` in `zyn-object-node.rs` lists every op with no wildcard, so the node does
   not compile until you decide whether it issues supply.
8. **Vectors.** Add the op to `zynzapd/src/market_vectors.rs` so Rust pins its bytes, then add it to `OP_DEFS` in
   `packages/zyn-sdk/src/ops.ts` and the case table in `test/vectors.test.ts`. The drift tests fail until the SDK's
   tag, field order and program match Rust, and `sdk_vectors.rs` checks the round trip, field order and program.
9. **Docs.** `docs/RPC.md` regenerates from `src/rpc-methods.ts` if you add an RPC method.

## Programs (built; devnet only)

`DECISIONS.md` §2.5 describes three stages: **stage 0** compiled-in rules; **stage 1** programs as rv32im ELF
binaries, where the `program` field already named in every intent names the program's code; **stage 2**
permissionless deployment. Stages 1 and 2 are built (§197): `zyn-rv` runs the ELF, `objectvm::programs` holds programs
and their value, `programs/zyn-program` is the SDK to write one, and the TypeScript SDK and Nap deploy and call them.
Everything is in `docs/PROGRAMS.md`.

They run on the devnet chain 7. On mainnet and testnet every program op is refused until an activation epoch is set
after a journal scan, like the other gated rules. Until then, describe Zyn as an application execution layer, not as a
platform anyone can deploy to and not as Zcash smart contracts (§103.5). Nothing proves a program's transitions:
settlement stays threshold-signed (§131).

## Reference

- `docs/RPC.md`: every node method, its fields and door.
- `docs/PROGRAMS.md`: writing, deploying and calling programs.
- `SPEC.md` S1, S5, S10-S14: the rules a new op must keep.
- `packages/zyn-sdk/src`: the code; `test/` shows each call used.
