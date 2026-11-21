# Scheduled ZEC: subscriptions, vesting and locks from any Zcash wallet

Design, 26 Oct 2026. Status: agreed with the user in conversation; phase 1 (locks and vesting) built on branch zec-locks, testnet deploy pending.
Builds on the Zyn Pay ledger and node (2026-10-23-zyn-scheduled-payments-design.md,
live on testnet 212 since 24 Oct) and replaces that spec's merchant side.

## Why

The user, 26 Oct: "zynpay's user shouldn't even touch zyn at all, the point
is to help zec native business to have scheduled transactions."

Zcash cannot schedule a shielded payment. Every spend needs a fresh proof
made with the spending key, so a ZEC subscription needs the customer's wallet
open each period. CipherPay's subscriptions send an invoice each time. ZEC
also has nothing like Streamflow, the Solana app for vesting and token locks
that launches use to show buyers that supply cannot be dumped before a date.

Zyn can keep a schedule and pay it out from the vault. This product puts that
behind pages that speak only ZEC: people pay with a ZIP-321 request from any
Zcash wallet and receive shielded ZEC at their own address. Zyn is the
engine. People never see it unless they ask.

## Who it is for

- **ZEC-native businesses** that want recurring revenue (subscriptions,
  memberships, donations plans), and their customers.
- **Teams, DAOs and grant givers** paying out over time (vesting), and anyone
  who wants a public, checkable lock on their own ZEC.
- **Jade launches** (tokens already on Zyn) that want "team supply locked",
  the use that made Streamflow popular.

## Goals

1. Pay in with any Zcash wallet (Zashi, Ywallet, Zingo, Nap) through one
   ZIP-321 request. Pay out as shielded ZEC to an address the person gave.
2. Three uses on one engine: **subscription**, **vesting**, **lock**.
3. A public **lock page** that anyone with the link can open, showing the
   lock's terms and progress and no addresses.
4. Cancel, stop and top-up without a visible Zyn account, using a passkey.
5. A merchant API with webhooks; the merchant gives a shielded address and
   never runs a Zyn account.
6. The same lock page and rules for Jade tokens.

## Non-goals

- Per-second streaming. Every ZEC payout is a real Zcash transaction with a
  fee; releases go in steps.
- Non-custodial schedules (each payment signed ahead by the customer's
  wallet). No Zcash wallet supports it today.
- Zyn contacting customers. Zyn does not know who they are; the merchant
  reminds its own customers.
- Shop plugins (WooCommerce and others). Later, on the same API.
- Prices in dollars. Amounts are in ZEC (or the Jade token).
- Changing a payout or refund address after creation.

## Anti-goals (a failure even if it works)

- Anyone needing Nap, a Zyn account, or Zyn's vocabulary to use it.
- Any key that can send money somewhere other than the addresses fixed at
  creation.
- A key kept only in browser storage, so clearing a cache loses it.
- Marketing slogans in the product, or explaining basics ZEC users know
  (~/.claude/CLAUDE.md, docs/MESSAGING.md).

## Decided with the user

- **Custodial is accepted.** Money set aside sits in Zyn's threshold vault
  until it is paid out. The user, 26 Oct: "custodial is ok, they can just
  prepay monthly amount anyways." People choose how much to set aside, with
  no cap: as much as they want, or one period to keep their risk low.
- **Lock pages are public to anyone with the link.**
- **Lock and vesting terms are public on the ledger** (26 Oct): amount,
  asset, schedule, released so far, who can stop it and state are readable by
  id, and ZynScan shows them. Addresses and the owner's account stay hidden.
  Subscriptions stay blinded, as Pay is today.
- **Jade locks name their creator check:** the ledger records whether a lock
  was made by the coin's creator, and the lock page shows "Locked by the
  coin's creator" without naming the account.
- **Identity:** a hidden Zyn account is made for each person, as Zyn Lend
  does. Its Zyn id is shown only if they ask. Browser storage alone is not
  acceptable ("cache cleanup will wipe it out"). The key is kept in a
  passkey.
- **Order:** lock and vesting first, subscriptions with the merchant API
  second, Jade token locks alongside.

## The three uses

| | Subscription | Vesting | Lock |
|---|---|---|---|
| Pays | merchant, every period | beneficiary, after a cliff, in steps | owner (or a named address), on a date |
| Who can stop it | the customer | the grantor, or nobody (chosen at creation) | nobody |
| What stopping does | unpaid periods go to the refund address | unreleased amount goes to the grantor's refund address | — |
| Top-up | yes, any number of periods | no | no |
| Public page | no (merchant and customer only) | yes, by link | yes, by link |

A lock is a vesting grant with one release and nobody able to stop it. The
builder may model all three as one schedule with options.

## What people do

### Customer (subscription)

1. On the merchant's site: picks a plan, then on Zyn's hosted page chooses
   how many periods to set aside and gives a shielded address for refunds.
2. The page makes the hidden account and saves it to a passkey.
3. The page shows one ZIP-321 request (QR and link) for the total. The
   customer pays it from any wallet and may close the page.
4. Each period Zyn pays the merchant. The customer does nothing.
5. Top up: the merchant's site links to the hosted page, which shows a
   ZIP-321 request for more periods. No passkey is needed to pay in.
6. Cancel: the hosted page asks for the passkey; unpaid periods go to the
   refund address as shielded ZEC.

Paying too little or too much still works: whole periods are counted, and
the remainder comes back on cancel or when the schedule ends.

### Grantor or owner (vesting and lock)

1. On the hosted page: amount, and either an unlock date (lock) or a cliff,
   a step (daily, weekly or monthly) and a number of steps (vesting). For
   vesting, whether the grantor can stop it. The beneficiary's shielded
   address and, for vesting, a refund address.
2. Passkey saved, ZIP-321 request paid from any wallet, as above.
3. They get the lock page link to share.
4. Releases go to the beneficiary on schedule. A grantor allowed to stop
   vesting does it with the passkey; the unreleased amount goes to their
   refund address.

### Anyone with the lock page link

Sees amount and asset, the unlock date or release schedule, released so far,
remaining, who can stop it (nobody, or the grantor), state (waiting for
payment, active, finished, stopped), and that Zyn's threshold vault holds
the ZEC. A link to ZynScan lets them check the ledger rather than take the
page's word: ZynScan reads the same public terms by id from the ledger. No
addresses, accounts or wallets are shown.

### Merchant

Gives a shielded payout address and a webhook URL; gets an API key. No Zyn
account is visible to them. *My call:* in v1 the team issues merchant keys
(no self-serve signup); self-serve comes with the plugins. The service runs
beside the sequencer (Hetzner for testnet, Contabo for mainnet), because it
reads schedules through the operator's tier-2 view to send webhooks.

- **API** under `/v1`: `POST /subscriptions` (plan, amount per period,
  period, number of periods or open-ended, merchant reference; returns the
  hosted page link; Idempotency-Key), `GET /subscriptions/:reference`,
  `GET /payments/:id`.
- **Webhooks**, versioned, each with an event id and a timestamped HMAC
  signature: `subscription.funded`, `payment.succeeded`,
  `subscription.runs_out` (sent ahead of the last funded period),
  `subscription.unfunded`, `subscription.resumed`, `subscription.cancelled`,
  `subscription.ended`.
- Each payout reaches the merchant's address with the merchant's reference
  in the memo.
- Refunds of individual payments: not in v1. *My call.*
- Open-ended subscriptions (no end date) are allowed: they run while funded,
  and `subscription.runs_out` is sent ahead of the last funded period.
  `subscription.ended` is sent only for subscriptions with an end. *My call.*

## Identity: the hidden account and the passkey

- On first use the page makes a Zyn account from fresh entropy, derived as
  Nap and Zyn Lend derive one (`apps/nap-web/src/embedded.js`). That
  account owns the schedule, so cancel, stop and top-up are ordinary signed
  pay ops.
- The 32-byte entropy is saved in a passkey as its user id, as the den
  saves its pass (`apps/cave-den/web/passkey.js`). The password manager
  syncs it across devices, and clearing the browser does not touch it.
  Creation does not finish until the passkey is saved.
- The 24 words are shown only on request ("Save access"). The Zyn id and
  Zcash addresses are shown only on request, as Lend's Addresses card does.
- Optional: open the same account by signing in with a Solana or EVM wallet,
  or with Nap, as on Lend.
- **Only where it can act.** A passkey is made only when the key can do
  something: a subscription (cancel, top up) or a vesting grant the grantor
  may stop. A lock, and vesting nobody can stop, makes no key at all; the
  deposit commitment alone binds the money to its terms. *My call.*
- **Without passkeys** (Tor and other privacy browsers, managers that do not
  sync): the page offers the 24 words instead, confirmed saved before the
  payment request appears. *My call.*
- **Bound to `pay.zyn-network.com`.** The passkey's relying party is the pay
  host itself, so no other Zyn site can read a stop key; a host rename needs
  the words. Changed after the audit (I6) from the parent domain
  `zyn-network.com`; see DECISIONS §189.10.
- **Money never passes through the hidden account.** Create-on-deposit puts
  the deposit straight into the schedule, and payouts and refunds are exits
  to fixed destinations, so the account never holds notes from these flows
  and has nothing to withdraw. It signs only cancel, stop and top-up.
  *My call.*
- **Stray money goes to the refund address.** Every creation asks for a
  refund address. For a lock it defaults to the payout address. A deposit
  below one period, a second payment to a lock, or any payment the schedule
  cannot take goes there automatically, minus the network fee. *My call.*
- **Damage rule.** The payout or beneficiary address and the refund address
  are fixed at creation, and the ledger refuses any op that changes them.
  The key can only cancel or stop (money goes to the refund address) and top
  up. A stolen key can end a subscription early and nothing else. A lost key
  loses the cancel button; payouts carry on.

## Money path

### In: one ZIP-321 payment, then nothing

The person pays once and may close the page. The schedule must start without
their browser coming back.

*Suggested (builder's call):* the deposit commitment (§146.3) is extended so
that it binds the schedule's terms as well as the hidden account. When the
operator commits the deposit, the ledger creates (or tops up) the schedule
directly, with no further signature. The terms are fixed by the commitment,
so the operator cannot alter them. A deposit too small for one period goes to
the refund address (see Identity).

### Out: vault payouts to fixed addresses

Payouts, releases and refunds are vault exits (`PendingExit`, settled by the
threshold settler in `zynzapd/src/object_exit.rs`), not claims for a Zyn
account. The schedule stores the exit destination commitments
(`H(address ‖ salt)`) for payee and refund. The page lodges the reveals with
the settler at creation, so every exit from this schedule is payable without
anyone coming back. The exit's memo carries the merchant's reference for
subscriptions.

The Zcash network fee is taken from the payout, as exits do today.

### Ledger changes needed

The builder settles the exact op shapes; the rules are:

- A schedule may name its payee and its refund as exit destinations
  instead of accounts. For these, `PayClock` creates an exit per payout, and
  a cancel or stop creates the refund exit at once.
- Vesting options: a cliff (first release date), a release count and step,
  and who may stop it: payer, or nobody. "Nobody" refuses `PayCancel`
  outright.
- No op changes a destination after creation.
- Create-on-deposit, as above.
- Lock and vesting terms live in a public (unblinded) state section, keyed
  by schedule id: amount, asset, cliff, step, count, released, who can stop
  it, state. ZynScan shows them by id. Payer account and destinations are not
  in it. Subscriptions stay in the blinded pay section.
- A Jade lock records whether its creator was the coin's creator (checked
  by the ledger at creation) as a public flag.
- Same refusals as Pay today (pay clock started, collection items for ZEC
  schedules, floors). The Jade lock is the one schedule kind whose asset is a
  Zyn token and whose payee is a Zyn account; it uses claims as Pay does now.

This is a chain-format change: verifier first (§51.8), testnet 212 first.

## Fees and minimums

- 0.5% of each payout or release, to the team treasury, as Pay today.
- *My call:* a minimum of 0.01 ZEC per period or release. The network fee
  (a ZIP-317 fee, about 0.0001–0.00015 ZEC) is taken from the payout. The
  create page shows the fee and the network fee inline before payment.

## Visibility (shown inline where people act)

- **Public:** subscriptions show no payer, payee, amount or address on
  chain or in ZynScan, as Pay today. Lock and vesting terms are public by id
  (ledger and ZynScan); never their addresses or owner.
- **Merchant:** its payments, matched by reference; never the customer's
  wallet or refund address.
- **Zyn's operator:** every schedule, payer account, and the payout and
  refund addresses (it must, to pay them). Every create page says so:
  "Zyn's operator sees who pays whom."
- **Custody:** stated inline before payment: Zyn's threshold vault holds the
  ZEC until it is paid out.

## Pages and copy

- Hosted pages: Subscribe, Lock, Vesting, and the lock page. *My call:* one
  host, `pay.zyn-network.com` (DNS is the user's).
- Plain labels; disclosures inline; anything that needs explaining goes in
  an "i" bubble. No slogans.
- Product name: open (see Open points).

## Order of work

1. **ZEC layer + lock and vesting (testnet 212):** ledger changes, settler
   reveals, create-on-deposit, hidden account with passkey, Lock and
   Vesting pages, lock page, ZynScan link.
2. **Subscriptions:** Subscribe page, top-up and cancel, merchant API and
   webhooks (multi-merchant service, records keyed by merchant id).
3. **Jade token locks:** lock page and create flow inside Jade.
4. **Mainnet 26460:** after the NU7 ledger switch, the mainnet node's
   `save_pending` fix and the popup notices (§188.27).

## What exists to reuse

- Pay ledger ops 69–74, the pay clock and `zyn_paySchedules`/`zyn_payPayments`
  (`objectvm/src/pay.rs`, `zynzapd/src/bin/zyn-object-node.rs`).
- Deposit commitments and `ClaimDeposit` (§146.3).
- Vault exits and the settler (`zynzapd/src/object_exit.rs`).
- Account derivation (`apps/nap-web/src/embedded.js`, Lend's
  `app/public/zec-keys.js`), the den's passkey store
  (`apps/cave-den/web/passkey.js`).
- Nap's Pay path stays as built and is not extended: the existing
  `zyn_payCreate` (payee a Zyn account) keeps working for Zyn-native
  merchants. Nap users use the new pages like anyone else, paying the ZIP-321
  request from Nap's shielded ZEC. *My call.*

## Testing

- Ledger: unit tests for each new rule (fixed destinations, stop authority,
  cliff and steps, create-on-deposit, exits per payout), and replay of
  testnet history unchanged.
- Live e2e on testnet 212 with testnet ZEC: create a lock and a vesting grant,
  pay the ZIP-321 request from a separate wallet, see the release reach the
  beneficiary's address, stop the vesting grant with the passkey (a virtual
  authenticator), see the refund arrive. The same for a subscription with
  webhook delivery checked.
- Lock page: shows no address; matches ZynScan.

## Open points for the user

- Product name for the hosted pages (Zyn Pay covers subscriptions; locks and
  vesting may want their own). Not blocking: passkeys bind to the parent
  domain.
