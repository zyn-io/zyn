# Running an outside verifier of Zyn

This guide is for someone outside the Zyn team who wants to check Zyn mainnet
(chain id 26460) independently, and say publicly what they found.

## What you check

Zyn is an application execution layer built for Zcash. One operator sequences
it, and it anchors a state root to Zcash every so often. A verifier checks each
anchor without trusting the operator:

1. **The intents produce the root.** Your replica downloads every epoch's
   journal from the DA mirror, decrypts it, and replays it from genesis. It
   gets the same state root, or it stops and says `DISAGREES`.
2. **Every epoch was sealed.** A root over an epoch that was still open is
   refused.
3. **Zcash carries that root.** Each anchor names a Zcash transaction. Your
   replica reads that transaction from your own Zcash node and checks that its
   memo commits to the same root. This needs the vault's viewing key.
4. **One history.** Your replica remembers every anchor it verified. If a
   mirror later shows a different root for an epoch it already checked, it
   refuses it. It also follows the operator's sequencer handoffs, and it
   refuses anchors that the sequencer in charge did not sign.

**What you do not check.** Your replica cannot see whether the operator
excluded someone's intent. It cannot stop the operator, and it cannot move or
freeze money. Withdrawals depend on the threshold custodians. A verifier makes
one claim, "I reproduced root R at epoch E", and makes it in public.

### Before you agree: what you will see

The journal is encrypted so that the public cannot read it (DECISIONS §93). As
a verifier, you are handed the key that opens it. **You will see every
account's activity**: who holds what, every transfer, trade and listing. With
the vault viewing key you will also see every deposit to and withdrawal from
the vault. Treat both keys like a bank's customer records. Keep them on the
verifier host only, never in a backup you do not control, and never in a log.
If either key leaks, tell the team at once.

## What you need

| | |
|---|---|
| a Linux host with systemd, or Docker | 2 vCPU and 4 GB RAM for the replica |
| **your own Zebra node on Zcash mainnet** | ~300 GB of disk, synced. Never use one the team runs: a replica that asks the operator about Zcash checks nothing |
| outbound HTTPS | to the DA mirror. No inbound port is needed |
| a place to publish small static files | any web server, object storage or a Git repository page |
| this repository | to build `zyn-object-replica` and `zyn-verifier` (Rust 1.93+), or prebuilt binaries the team sends with their checksums |

## Step by step

### 1. Install

```
git clone https://github.com/zyn-io/zyn && cd zyn
sudo ops/verifier/install.sh --name <your-name>
```

This builds the two binaries and creates the `zyn-verifier` user, the
`/var/lib/zyn-verifier` directories and `/etc/zyn-verifier/verifier.env`
(copied from `ops/verifier/verifier.env.example`). It installs the systemd units
but starts nothing. It also creates **your verifier key**
(`/var/lib/zyn-verifier/verifier.key`, mode 600) and prints your **card**:

```
zyn-verifier-card/1 name=<your-name> sign=<hex> box=<hex> sig=<hex>
```

The card holds two public keys: one that signs your attestations and one that
secrets for you are sealed to. It carries no secret. Your key file is the
secret: back it up offline, because a lost key means a new card and a new
handover.

With Docker instead: `ops/verifier/install.sh --container`, then follow what it
prints. `ops/verifier/compose.yml` runs the replica and an attest loop from one
state volume.

### 2. Send the card, and confirm it by voice

Send the card line to the team by any channel. Then, on a call, read each other
its **fingerprint** (`xxxx-xxxx-xxxx-xxxx-xxxx`). `install.sh` printed it, and
the team prints it with `zyn-verifier check-card`. If the two differ, someone
changed the card on its way. Stop and send it again.

### 3. Receive the keys: a sealed handover

The team seals the DA key and the vault viewing key to your card's box key and
signs the file with their handover key. Only your verifier key opens it, so it
can travel by mail, chat or USB. Nobody pastes a key anywhere.

```
sudo -u zyn-verifier zyn-verifier open-keys \
  --key /var/lib/zyn-verifier/verifier.key \
  --from <the team's handover key, published below> \
  --in handover.bin \
  --out-dir /var/lib/zyn-verifier/keys
```

It writes `da.key` and `vault.fvk` (mode 600) and prints one fingerprint for
each. It never prints a key. Compare the fingerprints with the team on a call.
A handover that is signed by another key, altered, or sealed to another
verifier does not open.

### 4. Configure and start

Fill in `/etc/zyn-verifier/verifier.env`. Every `<…>` must be replaced:

| setting | value |
|---|---|
| `ZYN_DA_MIRRORS` | the public DA mirror URL (below). Read only: a verifier never holds a mirror token |
| `ZYN_DA_KEY_FILE`, `ZYN_VAULT_FVK_FILE` | the files from step 3 |
| `ZYN_ZEBRA_HOST`, `ZYN_ZEBRA_PORT` | **your** Zebra |
| `ZYN_FENCE_KEYS` | the fence public key (below) |
| `ZYN_FENCE_TERM` | the latest sequencer term, if there has been a handoff (below) |

Then:

```
sudo ops/verifier/install.sh --start
```

It refuses to start while placeholders remain or the DA key is missing. It
first runs one full pass in the foreground, so you see the first result
yourself: `epoch … root … OK` for each anchor. Then it starts
`zyn-verifier-replica.service`, which checks again every minute, and
`zyn-verifier-attest.timer`, which signs every 15 minutes.

### 5. Publish your attestations

`zyn-verifier attest` signs the replica's latest verified anchor and writes:

```
/var/lib/zyn-verifier/public/chain-26460-latest.json
/var/lib/zyn-verifier/public/chain-26460-epoch-<E>.json
```

Serve that directory as static files, at a URL you control, and tell the team
the URL and your card. The document looks like this:

```json
{"v":"zyn.attest.v1","chain":26460,"epoch":41,"root":"…","anchor_id":"…",
 "zcash_txid":"…","zcash_height":3550000,"term":0,"replayed":true,
 "zcash_checked":true,"terms_followed":true,"flags":7,
 "issued_at":1800000000,"verifier":"<your sign key>","sig":"…"}
```

It signs only what the replica verified and remembers. It refuses to sign when
the replica has not completed a pass in the last hour (`--max-age`). If your
replica runs without the viewing key, the document says `"zcash_checked":false`
and a reader sees that.

### Anyone can check an attestation

```
zyn-verifier check chain-26460-latest.json \
  --index <the public DA mirror URL> --verifier <your sign key>
```

It checks the signature, checks that the signer is the verifier you expect, and
checks that the public index lists the same root, anchor and Zcash transaction
at that epoch. The signed message is a fixed byte string, so a checker in any
language can verify it with Ed25519:

```
"zyn.attest.v1" ‖ chain u32 ‖ epoch u64 ‖ root 32 ‖ anchor_id 32
‖ len(zcash_txid) u8 ‖ zcash_txid ‖ zcash_height u64 ‖ term u64 ‖ flags u8
‖ issued_at u64 ‖ verifier 32
```

All integers are big-endian. `flags` holds 1 (replayed from genesis),
2 (anchor checked on Zcash) and 4 (sequencer terms followed). The test
`the_attestation_bytes_are_pinned` in `zynzapd/src/verifier.rs` pins one
example.

## When your replica says DISAGREES

That is the finding this exists for. Do not restart it to make it go away: it
remembers what it verified, and it will say the same thing again. Keep the log
lines and the replica directory. Then tell the team, and say so in public if
you choose: "my replica disagrees at epoch E: <the reason it printed>". The
common honest causes are a mirror that is behind (that is not a
disagreement: the replica waits) and a replica older than the operator's
release (upgrade, then check again).

## Values from the team

These are public. The team fills them in when the first outside verifier is
agreed.

| | |
|---|---|
| public DA mirror | `<ZYN_PUBLIC_DA_MIRROR_URL>` |
| fence public key (`ZYN_FENCE_KEYS`) | `<ZYN_FENCE_PUBLIC_KEYS>` |
| latest term (`ZYN_FENCE_TERM`) | none yet (term 0) |
| team handover key (`--from`) | `<ZYN_TEAM_HANDOVER_KEY>` |
| base root of 26460 | `da91df7dea062d274e9f972ce776c9b680472a1f834262438d3310153250b11b` |

## For the team: making a handover

On the box that holds the mainnet node's env file:

```
zyn-verifier sender-keygen /etc/zyn/verifier-handover.key    # once; publish its public half above
zyn-verifier check-card card.txt                             # the fingerprint to confirm by voice
zyn-verifier seal-keys --card card.txt --sender /etc/zyn/verifier-handover.key \
  --chain 26460 --env-file /etc/zyn/zyn-object-mainnet.env --out handover-<name>.bin
```

`seal-keys` reads `ZYN_DA_KEY` and `ZYN_VAULT_FVK` from the env file, prints only
fingerprints, and writes the handover (mode 600). Send the file, then compare
fingerprints on a call. Keep a list of who holds the keys. A handed-over key
cannot be taken back: the node seals with one DA key, and rotating it is not
built. A verifier that leaves can still read everything sealed with it.
