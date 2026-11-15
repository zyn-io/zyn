# Programs

A program is code you deploy to the object ledger and anyone calls: a `riscv32im` ELF, run by the node and every
replica on the same machine (`zyn-rv`), with its own address, storage and balances. This is stages 1 and 2 of
DECISIONS §2.5, built (§197).

**Where it runs today:** the devnet chain 7, from genesis. Mainnet (26460) and testnet (212) refuse every program op
until an activation epoch is set (`objectvm::programs::{MAINNET,TESTNET}_PROGRAMS_FROM`, `u64::MAX`), and on any chain
nobody may deploy until the operator sets the terms (`SetProgramTerms`).

Trust is the chain's: Zyn is operator-sequenced, and programs run under the same sequencer, replicas and threshold
vault as everything else (README). A program adds no bridge and no custody.

## What a call can lose

A call spends only the notes it names, and their value less the change is exactly what it **attaches**, asset by asset.
A program never sees or reaches any other note. So the most a call can take from its signer is its attachment, whatever
the code does. A call with nothing attached can take nothing. Nap says this on every approval.

A call names the code it runs: its `program` field is `program::of_code(code)` of the target's current code. If the
program's admin changes the code, every call signed for the old code is refused. Nobody runs code they did not sign for.

## Write one

```
programs/
  zyn-program/        the SDK: host calls, heap, panic handler, codec, linker script
  examples/           counter, testkit, vault, escrow, multisig, factory
  build.sh            builds them and copies each to objectvm/tests/programs/<name>.elf
```

Start from `programs/examples/counter`: copy the folder, rename the package, and build:

```
rustup target add riscv32im-unknown-none-elf
cd programs && cargo build --release
# target/riscv32im-unknown-none-elf/release/<name> is the ELF to deploy
```

```rust
#![no_std]
#![no_main]
use zyn_program::prelude::*;

entry!(main);

fn main() {
    if context::entry() == Entry::Init {
        return; // deploy runs main once with Entry::Init
    }
    let n = storage::get_u64(b"n").unwrap_or(0);
    if context::entry() == Entry::View {
        return ret(&n.to_le_bytes()); // a view returns without writing
    }
    storage::set_u64(b"n", n + 1);
    emit(&topic("counted"), &(n + 1).to_le_bytes());
    ret(&(n + 1).to_le_bytes());
}
```

`main` returning is success. `abort("why")`, `require!(cond, "why")`, a panic, a fault or running out of cycles fails
the call, and **everything** every program did in it is dropped: writes, payments, events, programs created. A program
cannot catch a callee's failure. What the caller pays for it:

- Where cycles are free (the terms' `cycle_price` is 0), nothing: the intent is refused (`Refused` and
  `ProgramFailed`) and the caller's notes are not spent.
- Where they are priced, the cycles it burned: the intent applies (`CallFailed` and `ProgramCharged`), the notes are
  spent, the cycles used are kept (and, for a deploy, the new code it carried: the journal keeps those bytes), and
  everything else (the attachments, the unused budget, the allowance) comes back as claims under
  `refundSource(caller, nonce)`.

An op the VM would refuse before running anything (code that does not load, notes that do not pay, a budget over the
limit) is refused at the node's door and never journalled (`ObjectVm::program_refusal`, the same checks the VM makes).

Release builds keep overflow checks on (`programs/Cargo.toml`): an overflow panics, so it fails the call.

### The SDK, `zyn_program`

| Module | What |
|---|---|
| `input()`, `ret(bytes)`, `abort(msg)`, `abort_with(code, msg)`, `require!` | In and out. A message keeps 96 bytes. |
| `emit(topic, data)`, `topic(name)` | Events, in the receipt and the node's index. 64 an intent, 1 KiB each. |
| `storage::{get, set, remove, get_u64, set_u64, get_i128, set_i128, get_hash, key}` | This program's key-value store: keys up to 64 bytes, values up to 8 KiB. |
| `context::{this, caller, caller_is_program, origin, code, epoch, seq, chain, depth, cycles_left, zcash_height, entry}` | Who and when. `origin` is the account that signed the intent; `caller` is who called this program (an account, or a program). |
| `value::{attached, attached_of, balance, pay_caller, pay_account, pay_program, mint, burn, asset_of}` | Value: what came with this call, what this program holds, payments, its own assets. |
| `programs::{call, create, code_of}` | Other programs. |
| `crypto::{sha256, keccak256, ed25519_verify, secp256k1_recover}` | Run by the host. `secp256k1_recover` returns an Ethereum address and refuses high-s. |
| `oracle::price(asset)` | The operator's posted lending price in USD (18 decimals), trusted as the operator is. |
| `codec::{Reader, Writer}` | Little-endian integers, 32-byte ids, u32-length-prefixed bytes. The TypeScript SDK's `ProgramWriter`/`ProgramReader` are the same. |

Amounts are 18-decimal fixed point (`WAD`), as everywhere on the ledger.

### Value

- **In:** what a `Call` attaches is in the program's balance before it runs (`value::attached`). Another program
  attaches from its own balance (`programs::call(target, input, &[(asset, amount)])`).
- **Out, to the caller:** `pay_caller` makes a claim for an account (redeemed into notes with the ordinary `Claim`
  intent, under `claimId(callSource(caller, nonce), k)`, from the call's nonce only the caller holds), or moves a
  balance to a calling program. At most 32 such claims an intent.
- **Out, to anyone else:** `pay_account(asset, amount, account, reference)` makes a claim under
  `payId(program, account, reference)`. Tell the recipient the reference. Two payments under one reference to the same
  account and asset add up; a reference names one asset, so pay different assets under different references. Anyone who knows the reference and the account can look the claim up, so use a reference
  only the recipient knows when the amount is private.
- **Between programs:** `pay_program`.
- **Its own assets:** `mint(tag, amount)` issues `programAsset(this, tag)` to the program; only it may `burn` them. They
  are ordinary assets on the ledger: notes, pools, listings. One unit of a tag of its own is an NFT. Like pool shares and
  launched tokens they were made here, so none leaves for Zcash, is bridged, or quotes a launch or a curve.

A payment that cannot be made (too little held, a bad recipient) returns an error and moves nothing: the program
decides whether that fails the call.

### Composition

`programs::call` runs another program synchronously, at most four deep, sharing the intent's cycle budget. A program
already running in the intent cannot be called again, itself included: there is no re-entry. `programs::create(code,
salt, init, allowance)` makes a program from uploaded code at `programAddress(this, salt)`, with `allowance` bytes of
this program's storage and no admin, and runs its init (at most 8 an intent).

### Naming nobody

The ledger keeps accounts private: notes are sealed, and the node never serves who called or deployed a program. A
program's storage, events and views are another matter: they are whatever its code makes them, and the operator, every
replica and anyone asking a view can read them. So a program that stores the accounts it deals with publishes them.

Store commitments instead, and pay by withdrawal. `programs/examples/escrow` and `auction` do both:

- Keep `sha256(account ‖ id)`, never the account. A party proves who they are by calling: the program recomputes the
  commitment from `context::caller()`.
- Let whoever is owed call `withdraw` and pay them with `pay_caller`: the payment is a claim under their own call's
  nonce, so no account is written down to pay it.
- A counterparty hands over `sha256(account ‖ id)` from their own wallet, never the account.

Amounts and balances stay visible at this tier, as a pool's reserves are.

### What a program does not have

No clock but the epoch and the recorded Zcash height, no randomness (use commit and reveal), no network, no floats (the
instructions do not exist), and no access to notes. Programs cannot call the built-in market, curves or lending
directly: they hold their own state.

## Costs and limits

The operator sets `SetProgramTerms { fee_asset, byte_price, cycle_price, max_cycles }`. Fees go to the protocol pot.

- **Storage is bought**, not rented: deploying pays code bytes (when the code is new), the allowance and 256 bytes of
  record at the byte price, and `FundProgram` buys more (anyone may). A stored entry costs its key, its value and 32
  bytes. A write past the allowance fails the call.
- **Only a devnet may give these away**: on any other chain the terms must price both storage and cycles.
- **Code is carried once.** Code already uploaded is named by its id with no bytes (`deployOp({ uploaded: true })`; the
  CLI checks); carrying it again is refused.
- **Cycles are paid** at the cycle price. A deploy or call pays for the budget it names up front (`callFee`), keeps
  paying only for what it used, and gets the rest back as a claim under `refundSource(caller, nonce)` (`refundClaims`
  lists the ids; Nap and the CLI collect them). A call that brings no notes where cycles are priced is refused before it
  runs. A chain that prices cycles at 0 gives compute away; the node's door then counts a program op that spends no note
  as a free intent (a few per client an epoch).

Cycles: one per instruction, plus the host's charge for each syscall (`objectvm::programs::cost`: storage writes 1,500
plus 2 a byte, an Ed25519 check 40,000, a call 5,000, starting a program 1 per 8 bytes of its code, ...). Every intent
names its budget, at most the terms' `max_cycles` and never more than 50,000,000. The interpreter runs about 200
million instructions a second, so 20 million cycles is about a tenth of a second of the sequencer's time.

| Limit | Value |
|---|---|
| Code | 96 KiB (a frame is hex inside a 256 KiB request) |
| Memory per running program | 1 MiB: code and data from 0x1000, heap to 0xC0000, stack the last 256 KiB |
| Input, return data | 16 KiB each |
| Storage key / value | 64 bytes / 8 KiB |
| Depth | 4 |
| Attachments | 8 assets |
| Allowance | 64 MiB a program |

## Deploy and call it

From TypeScript (`packages/zyn-sdk`, `src/programs.ts`):

```ts
import { ZynClient, RawKeySigner, Programs, deployOp, callOp, callFee, programAddress, codeHash, callClaims, refundClaims, ProgramWriter } from '@zyn/sdk';

const client = new ZynClient({ url, chain: 7, trustFirstEpoch: true });
const programs = new Programs(client);
await client.submit(signer, deployOp({ deployer: signer.account, code: elf, salt, nonce, allowance: 16_384, inputs, change }));
const address = programAddress(signer.account, salt);

const { code } = (await programs.get(address))!;          // sign for the code it runs now
const { cyclePrice } = (await programs.terms())!;
// inputs pay the attachment and callFee(cyclePrice, maxCycles) in the fee asset
await client.submit(signer, callOp({ caller: signer.account, target: address, code, input, nonce, maxCycles, attach: [{ asset, amount }], inputs, change }));
const owed = await client.claims([...callClaims(signer.account, nonce), ...refundClaims(signer.account, nonce)]);   // what it paid back, and unused cycles

const { output } = await programs.view(address, new ProgramWriter().u8(2).finish());
const events = await programs.events(address, { afterSeq: 0 });
```

`bash packages/zyn-sdk/scripts/programs-quickstart.sh` runs all of it against a local devnet node: the operator opens
programs with storage and cycles priced, a vault is deployed and paid for, ZEC.zy is wrapped and unwrapped through it
with each call's unused cycles taken back, its view and events are read, and a counter counts.

From a terminal, `packages/zyn-sdk/scripts/program.ts` (`ZYN_NODE`, `ZYN_CHAIN`, and `ZYN_KEY` for what it signs):

```
node packages/zyn-sdk/scripts/program.ts register
node packages/zyn-sdk/scripts/program.ts deploy target/riscv32im-unknown-none-elf/release/amm --init <hex> --immutable
node packages/zyn-sdk/scripts/program.ts call <program> --input 00 --attach <asset>:10 --attach <asset>:40
node packages/zyn-sdk/scripts/program.ts claim <nonce printed by call>
node packages/zyn-sdk/scripts/program.ts view <program> --input 03
node packages/zyn-sdk/scripts/program.ts events <program>
```

From a site, through Nap (`apps/nap-web/src/connect-ops.js`):

| Method | |
|---|---|
| `zyn_programCall { program, input?, attach?, code?, maxCycles?, title? }` | Nap reads the program from the chain, shows the code, whether it can change, and what is attached as "the most this can take", signs, submits and collects what the call paid back. `code` refuses if the program's code is not what the site expects. Returns `{ output, cycles, events, collected }`. |
| `zyn_programView { program, input? }` | A view, public. |
| `zyn_programInfo { program }` | The record, public. |

The node's methods: `zyn_program`, `zyn_code`, `zyn_programTerms`, `zyn_view`, `zyn_programEvents` (`docs/RPC.md`).

A view has no signer: the program sees the zero account as caller and origin. A program that answers about an account
takes it as input, and its answer is public. Views run on a copy of the programs taken after every intent that changed
them, so they never hold the node; their cycles are budgeted at 10M a second per client and 100M a second in all, past
which the node answers "too many views this second".

## Upgrades

`Deploy` names an admin (the SDK defaults to the deployer; `null` makes it immutable). The admin's `Upgrade` replaces
the code and passes or drops the role; dropping it is final. The record says whether a program can change; the node
does not name the admin, because it is an account.

## Testing

`objectvm::devkit::DevChain` runs your program against the real ledger in a `#[test]`, through `apply` exactly as a
node does, checking conservation and the state's round trip after every step (`objectvm/tests/devkit.rs`):

```rust
let mut c = DevChain::new();                 // chain 7, programs open
let alice = c.account(1);
c.mint(alice, DevChain::ZEC, 10);
let p = c.deploy(alice, &std::fs::read("my.elf")?, &[])?;
let out = c.call(alice, p, &[0], &[(DevChain::ZEC, 4 * DevChain::WAD)])?;   // Err(DevError::Failed { message, .. }) if it fails
c.redeem(alice, &out.claims);
let answer = c.view(p, &[2])?;
```

`objectvm/tests/programs.rs` does the same for every example. `bash programs/build.sh
--check` fails if a committed example ELF no longer matches its source.

## Privacy

A program's storage, balances and issued supply are tier 2, like a pool's reserves: the operator and replicas read them,
the published sections commit to them, and its views answer whatever its code answers. Who deployed or called a program
is not served. Notes stay private; what a holder attaches becomes the program's.

## What is not built

- **Proofs.** The ELF is the artefact a zkVM would prove, but nothing proves a transition today (§131: settlement is
  threshold-signed). The syscall interface is Zyn's own, not SP1's or RISC Zero's.
- **Incremental state.** The programs section is recomputed from every program's storage at each seal: fine at devnet
  size, linear in total storage (ZVM.md §5).
- **A gas market.** Cycles are bounded per intent, and the node's doors limit how many intents an account sends; there
  is no fee per cycle.
- **Calls into the built-in market, curves and lending** from a program.
