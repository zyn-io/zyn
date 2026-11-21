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

The niche, fixed 30 Oct 2026 (§192): **the app layer for shielded ZEC.** The
users are people who already hold ZEC and today must unshield and leave Zcash
to trade, lend or launch. Not an agent layer (nothing for agents is built;
ZynRouter is a later chapter) and not an institutional chain (the trust model
below says otherwise; `docs/ENTERPRISE.md` is a later document).

What we are building towards — the hero headline, one sentence:

> **Private finance for ZEC holders.**

It names the destination, not today: the trust section beside it says the
operator sees positions and trades now. Other coins (SOL, ETH, BTC, BOLD)
come in as what ZEC holders trade against, not as the audience. It replaced
"Private finance for every asset, powered by Zcash." (30 Sep), which named no
one. Slogans belong only in landing-page sections after the hero and in posts:

> **Use your ZEC without unshielding it.**

True because deposits come from and exits go to shielded addresses, and the
public sees neither. Never without the trust line in the same place: run by
the Zyn team today; the public cannot see who holds or trades, the operator can.

Internal reference products, never public comparisons: MagicBlock (an
operator-run app layer on another chain; it calls itself a rollup, which we
are not) for the product, and sBTC (Bitcoin cannot check the layer either, so
a threshold of signers holds the coin) for custody.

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
| the app layer for shielded ZEC | the MagicBlock of Zcash; Zcash's L2; the ZEC rollup | a comparison with a self-described rollup brings back the claim we deny |
| **anchors to Zcash when ZEC moves in or out** | anchors every epoch; anchors daily | §164: anchors go out on a deposit's or an exit's request; mainnet has none on a timer, and a quiet ledger goes without |
| like sBTC on Bitcoin, a threshold of signers holds the ZEC; **today they are the Zyn team's machines** | trust-minimised custody; decentralised signers | two of three of our machines; say whose |
| Zcash-anchored; anchor-transaction finality comes from Zcash | settled on Zcash; inherits Zcash security/finality | Zcash finalises the anchor tx and its 32-byte commitment, not the state behind it |
| users can publish signed intents through Zcash, making censorship **detectable** | you can always get a transaction in; censorship-resistant execution | a `Censored` record evidences a refusal; it does not compel execution |
| Zyn Pay is **built, not in use**: a payment schedule **pays from funds set aside at approval**; cancel and what has not been paid comes back | auto-debit; we charge your wallet | the ledger cannot take from notes; the payer sets the money aside first |
| Zyn Pay's public ledger **does not show** who pays whom on a schedule; the operator sees it today | private subscriptions; anonymous payments; amounts are hidden | tier 2, as everywhere on Zyn; anyone holding a schedule or payment id can read it (§188.11); the published ZYN pot figure can show a payment's approximate size while the pot is thin (§188.17) |
| **Lock or vest ZEC from any Zcash wallet**; **releases arrive as shielded ZEC**; **Zyn's threshold vault holds the ZEC until it is paid out** (built, testnet) | trustless; non-custodial; auto-debit | the vault is two of three of our machines and the operator sees who pays whom (§189.2); a lock or vesting grant is funded by a payment you make once, and Zcash cannot be debited later; lock terms are public by id, addresses are not (§189.3) |
| users hold a **verifiable account-state proof** against an anchored root | trustless exit; you can always leave; nobody can trap your assets | nothing on Zcash consumes an exit proof; `confirm_withdrawal` needs a settlement signer |
| **withdrawals depend on the Zyn-operated threshold custodians** | trustless bridge | say it plainly; it is the single most important disclosure |
| a stranger **cannot see who holds what, or how much**: notes are published sealed to their owner, and each wallet decrypts its own | private by default; private to your key; known only to your wallet; account reads require the holder's signature | the operator and authorised verifiers see the journal; there is no signed read either: wallets scan `zyn_published`, and a stranger still sees that notes moved, when, and of what kind |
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
- ~~**Forced inclusion**~~ — built for the retired account chain only; the
  object ledger has none today (§191.10), so do not lead with it.
- **Per-signer liveness and the backing requirement** — a threshold that clears
  cannot hide a signer who checked nothing.

A custodian cannot produce any of these. That is the pitch, and it does not
need to be inflated to work.
