# What Zyn may be said to be

One page, because every overclaim so far came from translating an accurate
sentence into a friendlier one and gaining a guarantee on the way (§103.8).
This exists so the friendly version is a lookup, not a fresh translation.

**Rule: if a claim is not on this page, it has not been checked. Check it
against the code, then add it here.**

## The canonical description

> **Zyn is an application execution layer built for Zcash. It runs deterministic
> application state machines, batches their activity, and anchors state
> commitments to Zcash.**

What we are building towards — the hero headline, one sentence (30 Sep 2026):

> **Private finance for every asset, powered by Zcash.**

It names the destination, not today: the trust section beside it says the
operator sees positions and trades now. "Powered by", not "built on": ZEC,
the vault and the anchors are Zcash's, but Zcash does not secure Zyn's state,
and "built on" says it does. Slogans ("ZEC has private money. Zyn
gives it applications.") belong only in landing-page sections after the hero.

The hierarchy, which keeps getting flattened:

> **Cave** is the first consumer application powered by Zyn.
> **ZynZap/SwapVM** is Zyn's first execution environment (`SPEC.md`: "application #1").

## The trust model, stated whenever the pitch is

> Today Zyn is operator-sequenced. Bridged ZEC is backed by ZEC held in a 2-of-3
> threshold vault operated by the Zyn team. Zcash records deposits, withdrawals
> and anchor commitments, but does not validate Zyn state transitions.

## Say / do not say

| Say | Not | Why |
|---|---|---|
| an application execution layer **built for** Zcash | the execution layer **of** Zcash | "of" implies protocol recognition and inherited security; Zcash does not know Zyn exists |
| Zcash-anchored; anchor-transaction finality comes from Zcash | settled on Zcash; inherits Zcash security/finality | Zcash finalises the anchor tx and its 32-byte commitment, not the state behind it |
| users can publish signed intents through Zcash, making censorship **detectable** | you can always get a transaction in; censorship-resistant execution | a `Censored` record evidences a refusal; it does not compel execution |
| Zyn Pay is **built, not in use**: a payment schedule **pays from funds set aside at approval**; cancel and what has not been paid comes back | auto-debit; we charge your wallet | the ledger cannot take from notes; the payer sets the money aside first |
| Zyn Pay's public ledger **does not show** who pays whom on a schedule; the operator sees it today | private subscriptions; anonymous payments; amounts are hidden | tier 2, as everywhere on Zyn; anyone holding a schedule or payment id can read it (§188.11); the published ZYN pot figure can show a payment's approximate size while the pot is thin (§188.17) |
| **Lock or vest ZEC from any Zcash wallet**; **releases arrive as shielded ZEC**; **Zyn's threshold vault holds the ZEC until it is paid out** (built, testnet) | trustless; non-custodial; auto-debit | the vault is two of three of our machines and the operator sees who pays whom (§189.2); a lock or vesting grant is funded by a payment you make once, and Zcash cannot be debited later; lock terms are public by id, addresses are not (§189.3) |
| users hold a **verifiable account-state proof** against an anchored root | trustless exit; you can always leave; nobody can trap your assets | nothing on Zcash consumes an exit proof; `confirm_withdrawal` needs a settlement signer |
| **withdrawals depend on the Zyn-operated threshold custodians** | trustless bridge | say it plainly; it is the single most important disclosure |
| account reads require the holder's signature | private by default; private to your key; known only to your wallet | the operator and authorised verifiers see the journal |
| operator-sequenced; progressively minimising trust | decentralised; L2; rollup | one operator, and no fraud or validity proofs |
| a **programmable architecture** for ZEC applications | anyone can deploy; permissionless applications; Zcash smart contracts | `host.rs`: applications compile into the node |
| threshold-vault-backed ZEC | fully backed / 1:1 without qualification | backed, by a vault two of three of our machines can move |
| Zyn, the execution layer | the chain, our chain, a chain we built | "chain" invites *which consensus? who validates?* — the same questions "L2" invites, and it slipped through four drafts because it sounds harmless |
| how the VM clears / what the mechanism does | how our users trade / what traders get | **built and enabled is not in use.** Batch clearing is switched on in production and nothing has ever traded through it; describe the mechanism, never the usage |
| Cave: a **ZEC-settled object market** powered by Zyn | private object market (as a description of today) | privacy is the destination; keep it in the future tense |
| orders in an epoch **clear together at one price**, so there is nothing to sandwich inside a batch | MEV-proof; front-running is impossible | the sequencer still sees orders and can refuse or delay one; what it cannot do is profit from where an order sits in the batch (§137.1) |
| who traded, provided liquidity or committed to a sale is **not shown to the public** | private trading; anonymous launches | the operator sees every intent at tier 2; say so in the same breath (§137) |
| a launch sells **at one price to everyone**, and its pool's liquidity is locked | fair launch; rug-proof | "fair" and "rug-proof" are judgements about the creator; the mechanism is one price and locked pool shares, which is what to state |
| the market is **built and enabled** | people are trading / launching on Zyn | built and enabled is not in use — until something has traded, describe the mechanism only |
| who lends, who borrows and how much are **not shown to the public**; rates and rounded pool totals are | private lending; anonymous loans | the operator sees every position at tier 2 (§157.5); public totals are rounded snapshots (§157.14), which blunts inference, it does not make it impossible |

## The privacy sentence

Approved, and the strongest form currently true:

> The collection, the floor and the art are public by design. Who holds what is
> not visible to the public — the ownership journal is encrypted, and items are
> received into fresh per-collection accounts. It is visible to us and to
> authorised verifiers today; we are working toward a version where it is not
> visible to anyone.

Note the two halves. Dropping the second is the overclaim.

## Forum framing

> **Zcash has private money. We're building Zyn so that money has somewhere to
> do things.**
>
> Zyn is an application execution layer built for Zcash, beginning with Cave, a
> ZEC-settled consumer marketplace. Zyn currently uses an operator sequencer and
> a threshold vault, while committing application state to Zcash for public
> timestamping and verification.

## What is genuinely strong, and worth leading with

These survive scrutiny because they are receipts rather than adjectives:

- **`backing.rs`** — a signer refuses to endorse a credit its *own* Zcash node
  cannot see. Proof of reserves by construction, not an attestation.
- **`exitproof.rs`** — a holder keeps evidence of what they held, checkable
  against an anchored root without our cooperation. *(Evidence, not a
  withdrawal. Say which.)*
- **Forced inclusion** — a refusal to sequence becomes a record.
- **Per-signer liveness and the backing requirement** — a threshold that clears
  cannot hide a signer who checked nothing.

A custodian cannot produce any of these. That is the pitch, and it does not
need to be inflated to work.
