// The node's JSON-RPC methods, as documentation data.
//
// `docs/RPC.md` is generated from this table (`scripts/gen-rpc-doc.ts`), and
// `test/rpc-reference.test.ts` checks the table against `zyn-object-node.rs`
// in both directions: a method added to or removed from the node, or a
// parameter it starts reading, fails the test until this file says so.

export type Door =
  /// Anyone may call it.
  | 'public'
  /// The holders' door: needs a signed frame, no token.
  | 'holder'
  /// Needs the operator's `ZYN_SUBMIT_TOKEN`. Not for apps.
  | 'operator'
  /// Passed on to another service of the node's host; it checks everything itself.
  | 'forwarded';

export interface RpcMethod {
  door: Door;
  summary: string;
  /// Request fields (top level of the body, not `params`), by name.
  params: Record<string, string>;
  /// What `result` holds.
  result: string;
  /// The SDK call that wraps it, if there is one.
  sdk?: string;
}

const ids = (n: number) => `Comma-separated 32-byte hex ids, at most ${n}.`;

export const RPC_METHODS: Record<string, RpcMethod> = {
  zyn_status: { door: 'public', summary: 'Chain id, epoch, sequence, counts, reconciliation, anchoring and the state root.', params: {}, result: 'Object: `chain`, `epoch`, `seq`, `accounts`, `commitments`, `live`, `nullifiers`, `reconciled`, `offers`, `exits`, `anchored_epoch`, `anchored_height`, `anchor_txid`, `issued`, `deposits_credited`, `owed_zatoshi`, `synced_to`, `sync_target`, `sync_error`, `state_root`, `anchoring`.', sdk: 'client.status()' },
  zyn_anchors: { door: 'public', summary: 'The last ten epoch-to-Zcash anchors: whether roots are still landing.', params: {}, result: 'List of `{ epoch, height, txid, root }`.' },
  zyn_offers: { door: 'public', summary: 'Resting listings. The seller is not named.', params: {}, result: 'Object `{ total, offers }`; each offer `{ item, asset, collection, serial, price_asset, price, price_raw, fee_raw, pay_raw, nullifier, expires_at_epoch }` (first 1000).' },
  zyn_items: { door: 'public', summary: 'Which collection and serial each item asset is.', params: { assets: ids(512) }, result: 'List of `{ asset, collection, serial }` for the ones that are items.' },
  zyn_mintItem: { door: 'operator', summary: 'The primary sale\'s delivery: mint one item to a buyer, sealed to the viewing key they registered.', params: { token: 'The operator token.', collection: '32-byte hex.', owner: '32-byte hex account.', serial: 'Decimal serial.' }, result: 'Object `{ receipts, receipts_json }` (see `zyn_submitSigned`).' },
  zyn_history: { door: 'public', summary: 'A launchpad token\'s price points, for its chart and fill feed.', params: { token: 'The token\'s 64-hex address (required).', since: 'Only points after this (decimal, default 0).' }, result: 'List of price points (at most 5000).' },
  zyn_curveStats: { door: 'public', summary: 'Per curve token: first seen, last moved, price an hour and a day ago, a day\'s volume. Cached ten seconds.', params: {}, result: 'List of per-token objects.' },
  zyn_lendMarkets: { door: 'public', summary: 'Zyn Lend: pools, rates, posted prices and open auction lots, as of the last seal.', params: {}, result: 'Object of public lending figures. Errors until the node has sealed once.' },
  zyn_lendPositions: { door: 'public', summary: 'Lending positions by id. An id is `lendSource(owner, nonce)`, which only its owner can derive.', params: { ids: ids(240) }, result: 'List of position rows.' },
  zyn_market: { door: 'public', summary: 'Pools (reserves, shares, fee), curves, launches, sales, fees: the market\'s public face.', params: {}, result: 'Object; fields include `pools`, `fees` (`fees.bridge_bps`). The shape is the node\'s and grows.', sdk: 'client.market()' },
  zyn_witnessProof: { door: 'public', summary: 'A lock proof for a witness-locked note, from the last snapshot. Answers only a caller who names the note\'s full opening.', params: { asset: '32-byte hex.', owner: '32-byte hex account.', nonce: 'The note\'s nonce, 32-byte hex.', amount: 'Base units, decimal string.' }, result: 'The lock proof object (Nap\'s offline payments read it).' },
  zyn_witnessRoots: { door: 'public', summary: 'The recent snapshot roots, oldest first: what a recipient holds to check a lock proof offline.', params: {}, result: '`{ epoch, active, roots: [{ epoch, root }] }`. `active` is false where witnessed notes are not on.' },
  zyn_viewingKey: { door: 'public', summary: 'Where to pay an account: the viewing key it registered.', params: { account: '32-byte hex account id.' }, result: '`{ viewing }` (32-byte hex). Error if the account has not registered.', sdk: 'client.viewingKey(account)' },
  zyn_saleAllow: { door: 'public', summary: 'An account\'s place on a gated sale\'s list, by its blinded key, and tickets bought so far.', params: { collection: '32-byte hex.', key: '`saleAllowKey(collection, account)`, 32-byte hex.' }, result: 'Object with the listing and count.' },
  zyn_saleCredit: { door: 'public', summary: 'Sale credit (§182) by blinded keys only the wallet can derive.', params: { collection: '32-byte hex.', key: 'The credit key.', pending: 'Pending keys, comma-separated, at most 64.' }, result: 'Object with the credit held and pending.' },
  zyn_dao: { door: 'public', summary: 'A collection\'s DAO: terms, treasury, live passes, proposals and tallies.', params: { collection: '32-byte hex.' }, result: 'Object.' },
  zyn_memberPass: { door: 'public', summary: 'Whether a pass hash is a live member pass.', params: { collection: '32-byte hex.', pass: 'The pass hash, 32-byte hex.' }, result: 'Object with the answer.' },
  zyn_tickets: { door: 'public', summary: 'A sale\'s tickets: by `collection` all of them in draw order (ids only); by `ids` just those.', params: { collection: '32-byte hex (all tickets).', ids: ids(512) }, result: 'List of `{ ticket, collection, index, epoch, claimed }`.' },
  zyn_saleDraw: { door: 'public', summary: 'The posted draw and open-mint order as written beside the chain. Convenience only: check it against the posted roots.', params: { collection: '32-byte hex.', kind: 'Which file.' }, result: 'The file\'s JSON.' },
  zyn_waiting: { door: 'public', summary: 'Committed deposits waiting to be claimed, by key.', params: { ids: ids(512) }, result: 'List of `{ key, asset, amount }`.' },
  zyn_bridged: { door: 'public', summary: 'Assets bridged from other chains beside ZEC: what each is, from public facts.', params: {}, result: 'List of `{ asset, network, origin, decimals, issued }`.' },
  zyn_poolInfo: { door: 'forwarded', summary: 'The private channel relayers\' pool info, forwarded as it came.', params: { chain: '`eip155:<id>` for an EVM chain; omitted for Solana.' }, result: 'The relayer\'s answer.' },
  zyn_poolLeaves: { door: 'forwarded', summary: 'The private channel pools\' notes, forwarded.', params: { chain: 'As `zyn_poolInfo`.' }, result: 'The relayer\'s answer.' },
  zyn_poolRelay: { door: 'forwarded', summary: 'A spend relayed so no wallet of the holder\'s pays for it, forwarded.', params: { chain: 'As `zyn_poolInfo`.' }, result: 'The relayer\'s answer.' },
  zyn_receiptInfo: { door: 'forwarded', summary: 'Deposit receipts service, forwarded.', params: {}, result: 'The service\'s answer.' },
  zyn_receiptMint: { door: 'forwarded', summary: 'Deposit receipts service, forwarded.', params: {}, result: 'The service\'s answer.' },
  zyn_keyringGet: { door: 'forwarded', summary: 'The keyring (an account\'s key sealed for each linked wallet), forwarded.', params: {}, result: 'The service\'s answer.' },
  zyn_keyringPut: { door: 'forwarded', summary: 'The keyring, forwarded.', params: {}, result: 'The service\'s answer.' },
  zyn_keyringDelete: { door: 'forwarded', summary: 'The keyring, forwarded.', params: {}, result: 'The service\'s answer.' },
  zyn_bridgeReveal: { door: 'public', summary: 'A holder says where their exit of a bridged asset goes: `keccak(address || salt)` must equal what their withdrawal committed to, or nothing is written.', params: { address: 'Destination address on the other chain.', asset: '32-byte hex bridged asset.', salt: 'The holder\'s salt, hex.' }, result: 'Object.' },
  zyn_depositWatch: { door: 'public', summary: 'Register a deposit code for a bridge to watch. A code names no account. Bounded, remembered on disk.', params: { commitment: 'The deposit commitment, 32-byte hex.', network: 'Network name.' }, result: 'Object.' },
  zyn_depositWatched: { door: 'operator', summary: 'The deposit codes a bridge should watch.', params: { token: 'The operator token.', network: 'Network name.' }, result: 'List.' },
  zyn_bridgeExits: { door: 'operator', summary: 'The unpaid exits of one bridged asset, with where each goes when its holder has said.', params: { token: 'The operator token.', asset: '32-byte hex.' }, result: 'List.' },
  zyn_claims: { door: 'public', summary: 'What the ledger owes, by claim id. Ids derive from a nonce only the owner holds: there is no "claims for this account".', params: { ids: ids(256) }, result: 'List of `{ id, asset, amount }` (amount a decimal string in WAD units) for the ids that exist.', sdk: 'client.claims(ids)' },
  zyn_published: { door: 'public', summary: 'Everything a wallet needs to rebuild itself: every published note and every nullifier.', params: {}, result: '`{ outputs: [{ commitment, epk, ciphertext }], nullifiers: [...] }`, all hex.', sdk: 'client.published()' },
  zyn_submit: { door: 'operator', summary: 'Apply an intent as the operator\'s. For devnet consoles and bridges; closed to apps. On mainnet it issues nothing.', params: { token: 'The operator token.', intent: 'The intent as `encodeOp` / `encode_intent` produced it, hex.' }, result: 'Object `{ receipts, receipts_json }` (see `zyn_submitSigned`).' },
  zyn_depositAddress: { door: 'public', summary: 'Where to send Zcash so it becomes an object for this account. One address per account; no memo.', params: { account: '32-byte hex account id.' }, result: '`{ address, registered, note }`.' },
  zyn_resolveAddress: { door: 'public', summary: 'Which Zyn account a deposit address belongs to, if the vault handed it out.', params: { address: 'A Zcash address.' }, result: '`{ account }`.' },
  zyn_exitCommitment: { door: 'public', summary: 'The commitment a withdrawal names for an address and a salt (a pure function).', params: { address: 'A Zcash address.', salt: 'Salt, hex.' }, result: '`{ destination }`.' },
  zyn_exitReveal: { door: 'public', summary: 'Alias of `zyn_exitCommitment`.', params: { address: 'A Zcash address.', salt: 'Salt, hex.' }, result: '`{ destination }`.' },
  zyn_program: { door: 'public', summary: 'A program\'s public record: its code, the `program` a call into it names, whether its code can change, storage bought and used, balances and the assets it issues. No account is named.', params: { program: 'The program\'s address, 32-byte hex.' }, result: '`{ program, code, call_program, upgradable, created_by_program, allowance, used, entries, balances: [{ asset, amount }], issued: [{ asset, tag, supply }] }`, or null. The admin is an account and is not named; `upgradable` says whether one exists.', sdk: 'new Programs(client).get(address)' },
  zyn_code: { door: 'public', summary: 'Uploaded code by its id, so anyone can check what a program runs.', params: { code: 'The code id (`codeHash`), 32-byte hex.' }, result: '`{ code, size, bytes }` (bytes hex), or null.', sdk: 'new Programs(client).code(hash)' },
  zyn_programTerms: { door: 'public', summary: 'What deploying costs on this chain, and the limits. Null where programs are closed.', params: {}, result: '`{ fee_asset, byte_price, cycle_price, max_cycles, program_overhead, entry_overhead, max_code, max_input, deploy_program, fund_program, admin_program }`, or null. A call pays `max_cycles × cycle_price` up front and gets the unused part back.', sdk: 'new Programs(client).terms()' },
  zyn_view: { door: 'public', summary: 'Run a program read-only: nothing it does is kept, and writes, payments and events refuse. Nobody signed it, so the program\'s caller and origin are the zero account.', params: { program: 'The program\'s address, 32-byte hex.', input: 'Input bytes, hex (default empty).', max_cycles: 'Cycle budget, decimal (default and most 10,000,000).' }, result: '`{ output, cycles }` (output hex), or `{ failed: { program, code, message } }`.', sdk: 'new Programs(client).view(address, input)' },
  zyn_programEvents: { door: 'public', summary: 'Events a program emitted, oldest first, from the node\'s index (derived from receipts; the journal holds the whole history).', params: { program: 'The program\'s address, 32-byte hex.', after_seq: 'Only events of intents after this sequence number (default 0).', topic: 'Only this topic, 32-byte hex.', limit: 'At most this many (default 100, most 500).' }, result: '`{ events: [{ seq, epoch, program, topic, data }] }` (hex).', sdk: 'new Programs(client).events(address)' },
  zyn_paySchedules: { door: 'public', summary: 'Zyn Pay schedules by id. A schedule id derives from the payer and a nonce only the payer holds, so only the payer and whoever they gave it to can ask. The payer is never in the answer.', params: { ids: 'Schedule ids, comma-separated 32-byte hex (at most 256).' }, result: '`[{ id, payee, asset, amount, every: { unit, count }, index, remaining, pot, reference, state }]` for the ids that exist (amounts raw WAD integers).' },
  zyn_payPayments: { door: 'public', summary: 'Zyn Pay payments by id, as for `zyn_paySchedules`.', params: { ids: 'Payment ids, comma-separated 32-byte hex (at most 256).' }, result: '`[{ id, payee, asset, amount, at, fee, reference, refunded, refunds }]` for the ids that exist.' },
  zyn_payByPayer: { door: 'public', summary: 'The public locks and vesting grants a payer made, newest first: how the holder of a stop key finds their grants again. A private schedule is never listed.', params: { payer: 'The payer account, 32-byte hex.' }, result: '`{ ids }`, schedule ids as hex.' },
  zyn_payIntake: { door: 'public', summary: 'A lock or vesting grant funded from any Zcash wallet (scheduled ZEC). The request names `amount` (zatoshi per release), `every` (`days:N` or `months:N`), `first_due` (unix seconds), `periods`, `payout` and `refund` (Zcash addresses), `stop` (`payer` or `nobody`) and, with `stop` `payer`, `payer` (32-byte hex); the node commits to both destinations with fresh salts and answers the intake\'s own deposit address. ZEC sent there funds the schedule. Only where the node custodies a vault and runs its deposit bridge and exit settler.', params: {}, result: '`{ intake, address, payout }`: the intake id, the Zcash address to pay, and the payout destination as committed.' },
  zyn_payIntakeStatus: { door: 'public', summary: 'Where an intake stands, for its page: waiting for the payment, scheduled, or sent back to the refund address. It never says an address, a commitment or an amount, and an unknown id reads as waiting.', params: { intake: 'The intake id, 32-byte hex.' }, result: '`{ state: "waiting" | "kept" | "scheduled" | "returned", paid? }` (`kept`: a deposit the ledger kept whole; `paid` with `returned`).' },
  zyn_submitSigned: { door: 'holder', summary: 'The holders\' door. A frame is a signed envelope around one intent; the node checks chain, program, expiry, signatures and entitlement, then applies it.', params: { frame: 'The signed frame, hex (`signFrame`).' }, result: '`{ receipts_json, receipts }`. `receipts_json` is `{ version: 1, items }`: each item\'s `type` is the receipt variant, its other keys the Rust field names (ids as hex, amounts as raw WAD integers in decimal strings; `Refused` has `reason`, `Sealed` has `checkpoint`); read it with `receiptsOf`. `receipts` is the deprecated `Debug` text of the same receipts (`parseReceipts`), kept for older clients. The frame can be accepted and the intent refused: look for a `Refused` item.', sdk: 'client.submit(signer, op)' },
};
