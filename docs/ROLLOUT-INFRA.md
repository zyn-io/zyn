# Rolling out `hardening` and the infra streams

This is how the work on `infra` goes live on testnet 212 and mainnet 26460: the
custody hardening (CU-2), the custodian spend policy (CU-1, rounds 1 and 2), the
standby fencing, the alerts, the off-box backup, and the consensus rules that wait
on activation (DECISIONS §194.4). Two scripts do it. You run them, from a clean
checkout of the commit you mean to deploy.

- `ops/infra-rollout.sh <phase> <testnet|mainnet>` runs the phases.
- `ops/infra-activation-scan.sh <testnet|mainnet>` picks the activation epochs for phase 5.

Both scripts make no change by default. A run without `--execute` is a dry run.
It does the read-only checks against the hosts for real, and prints every change
it would make and the order it would undo them in. Add `--execute` to make the
changes. The script then asks before each step, unless you pass `--yes`.

## The rules the scripts keep

- **Testnet first.** A mainnet phase is refused until the same phase has passed on
  testnet with the same commit. Phase 5 needs testnet's 5c. Results go in
  `~/.zyn-rollout/state.log`, one line per result.
- **Each phase needs the one before it**, plus a phase 0 of this commit from the
  last 12 hours.
- **Gates after every step.** When a gate fails, the phase is put back in reverse
  order and recorded as `restored`.
- **A unit is replaced on its host, detached.** The new binary is checked by sha256
  against your local build. The old binary and env file are kept as
  `<file>.bak-<stamp>`, and if the unit does not pass its gate, the host puts them
  back by itself. If another unit runs the same binary, the new binary is installed
  beside it (`<bin>-<stamp>`) and only this unit is pointed at it, through the drop-in
  `zz-zyn-rollout.conf`.
- **Never set:** `ZYN_CUSTODY_UNSAFE_BLIND_MAINNET`,
  `ZYN_CUSTODY_UNSAFE_BLIND_TREASURY_MAINNET` and `ZYN_CUSTODY_UNSAFE_BLIND_SOL_BTC_MAINNET`.
  The script refuses to write any of them. It also refuses an env file that already
  has one, and stops until you remove it by hand.
- **No secret passes through the scripts.** Env changes are staged on the host from
  the file already there, and only the values the script sets are printed. Three
  secrets go in by hand on the host: the replica's PUT token, the alert bot token and
  the backup destination's credentials.

## Before you start: your decisions

Each of these has a safe default in the script. Change the default in the marked
block if you decide otherwise.

1. **Spend-policy caps**, in the POLICY BLOCK of `ops/infra-rollout.sh`.
   - 1 ZEC per transaction, 2 ZEC per rolling 24 h, and 0.01 ZEC of fees per 24 h.
   - The coordinator can rotate which two custodians it asks, so the vault can lose
     at most 3 × the daily cap ÷ 2 a day.
2. **Who approves spends above the caps.** Approvals are files written by running
   `zyn-custodian approve <digest>` on a custodian host. A large spend needs an
   approval on two hosts, so in practice this means who has access to two custodian
   hosts. It should not be root on Contabo.
3. **The fence key.** Generate it offline, on a machine that is not a server:
   - `zyn-standby keygen <file>`
   - `zyn-standby pubkey <file> > ~/.zyn-rollout/fence-<net>.pub`

   Decide who holds it. The default is one key per net. Also decide the lease:
   - Mainnet uses 0. The fence acts as soon as a handoff is seen, and the chain never
     pauses. It has only one mirror today, and a lease would stop the chain whenever
     that mirror is down.
   - Testnet uses 120 s.
4. **Which replicas the custodians and the node trust for exit attestations, and how
   many must agree.** The default trusts every replica that phase 1 keys, and needs
   all of them.
   - On mainnet that is the WSL replica alone. It runs beside share 03, so WSL plus
     Contabo could forge an attestation and sign with share 03.
   - Before mainnet phase 2, add a second mainnet replica on another host that holds
     a share (topology `REPLICAS`), so the quorum is 2.
   - The script warns until you do.
5. **The new mainnet vault (CU-5).** The vault made by the DKG has a viewing key with
   nk = rivk = 0, so `public.bin` is the full viewing key. If you will move to a new
   vault, do it while the vault is empty and before mainnet phase 2, so the outflow
   ledgers start on the vault they guard. A new vault means new share directories,
   and phase 2 would then have to run again.
6. **The activation epochs** come from the scan (below). Two of them have their own
   defaults:
   - Offline payments (`*_WITNESS_FROM`) stay off. The witness daemon is not part of
     this rollout.
   - The typed EVM rendering (`*_TYPED_FROM`) takes the same epoch as the rest.
7. **A mainnet custodian that also holds a SOL or BTC share** will not start under the
   new binary without an override, and the script never sets one. Move that share to
   its own unit first. There are no mainnet funds behind it. Phase 0 checks for this.
8. **Treasury item collections** (`POLICY_TREASURY_COLLECTIONS`). This applies only
   if a Zcash custodian also holds a treasury share. When it is empty, no item claim
   is allowed.
9. **The backup destination and the offline backup key.** Run `zyn-seal keygen` on a
   machine that is not a server.
10. **The alert bot token and chat id**, which you put on each host.

## The order

| Phase | What | Downtime | Watch |
|---|---|---|---|
| `0` preflight | Checks binaries, sealing, books, ZynScan, replicas, mirrors, custodian files, clocks (within 30 s) and free disk (5 GB). `--execute` also takes owner-only backups under `/root` on every host. | none | every line `ok` |
| `1` followers | The mirror first (new public `attest/` files, write-once `terms/`), then each replica, with `ZYN_REPLICA_DIR`, `ZYN_FENCE_KEYS` and an attest key generated on its host. | a few seconds per unit; anchors retry | `verified through epoch`, the attestation on the mirror, no `DISAGREES` |
| `2` custody | Each custodian in turn (CU-2 env, shares to 0600, the observe policy, replica keys, fence keys, WSL's Zcash view), then the coordinator (pinned `ZYN_CUSTODIANS`, `SPEND_OPS=on`, the same replica keys). The ledger init switch is removed right after each first start, and the removal is checked. | **anchors and exits pause** from the second custodian until the coordinator is back, about 5 to 15 min; the node restarts in about a minute | `share zcash … serving on`, `answering only chain …`, the round-one check, `anchor for epoch … broadcast` |
| `2air` | Mainnet only: after you have done the Air by hand. A round-one check that all three custodians answer. | none | `3 of 3 committed` |
| `2e` enforce | At least 7 days after phase 2, if no custodian logged `would refuse`. One custodian at a time. Each custodian must already have an outflow ledger; this phase never creates one. | each custodian restarts in a few seconds | the next anchor signs, no `zyn-custodian: refused` |
| `3` sequencer | The new ZynScan replays on a spare port and must agree first. Then fencing on the node (term 0; `ZYN_FENCE_TERM` stays unset at term 0), then ZynScan. | node about 1 min; ZynScan page shows stale data while it replays | `fencing ON — term 0`, `zyn_status` term 0 with the fence held, ZynScan `agrees` |
| `3b` backup | `zyn-backup` plus its hourly timer on the sequencer host. One backup is taken, then opened here with the offline key. | none | `zyn-backup: … sealed, sent to …`, the round trip |
| `4` alerts | `ops/alerts-setup.sh` for the net's host: `install`, `start`, `test`, `verify`. | none; the drop-ins take effect when you restart the units | a test message arrives |
| `5` activate | The consensus build: every replica first, then ZynScan (replayed first), then the sequencer. | node about 1 min | build constants match the proposal; replicas and ZynScan agree |
| `5c` confirm | Once the activation epoch has passed and an anchor exists past it: ZynScan and every replica still agree. | none | `agrees`, `verified through` past the epoch |

Mainnet is done after testnet has passed each phase. The usual sequence:

```
ops/infra-rollout.sh 0 testnet --execute
ops/infra-rollout.sh 1 testnet --execute
… 2, 3, 3b, 4 on testnet, then the same on mainnet …
ops/infra-rollout.sh 2air mainnet --execute     # after the Air
# a week later
ops/infra-rollout.sh 2e testnet --execute ; ops/infra-rollout.sh 2e mainnet --execute
```

### Phase 2 and the vault

The vault never runs on fewer than two working shares.

- **Custodians go one at a time.** If one fails, it and every custodian before it are
  put back, so the old coordinator again has all its shares.
- **The coordinator.** If it fails, it is put back, and then the custodians are put
  back in reverse order.
- **Pinning.** Each address in the node's `ZYN_CUSTODIANS` is pinned to the share
  identifier that actually answers there (`zyn-custody-check --who`). Each identifier
  must match one of the custodians just upgraded. On mainnet, the Air's address is
  pinned to share 2.
- **The no-spend check.** `zyn-custody-check` asks every custodian for round one only,
  as the coordinator. Round two is never sent, so nothing is signed. Testnet also
  waits for a real anchor to be signed. On mainnet, the next anchor is watched for an
  hour.
- **The Air (mainnet share 02)** has no ssh from here. Phase 2 prints its steps: the
  build, the chmod, the env lines and the restart. Until you do them, the vault runs
  on Hetzner and WSL. Then run `2air`.

### Phase 5: the consensus activation

The gated rules:

| Rule | Constant |
|---|---|
| Listing price cap, listing nullifiers, ciphertext cap, credit items and the floor, unbacked credit stays unbacked | `*_HARDENING_FROM` |
| The exit rules | `*_EXIT_RULES_FROM` |
| Stable deposit references, at a Zcash height | `*_OUTPUT_REFS_FROM` |
| The typed rendering that EVM signatures cover | `*_TYPED_FROM` |
| Offline payments (off) | `*_WITNESS_FROM` |

The constants are compiled in, so activation is a rebuild:

1. **Scan.** Run `ops/infra-activation-scan.sh <net>`, first as a dry run, then with
   `--execute`.
   - On the sequencer host, it replays the chain's own journal from genesis with the
     replica's decode path. It must reach the chain's latest anchor root.
   - For every record, it applies the record again with each gated rule forced on, and
     names the records that would have gone differently. It also counts EVM-signed
     records.
   - It writes `~/.zyn-rollout/proposal-<net>.txt` and sets nothing.
   - The proposed epoch is at least 72 h away at the fastest rate the chain has ever
     sealed at, rounded up. The proposed Zcash height is above both the tip and the
     bridge cursor, assuming 25 s blocks.
2. **Read the report.** Verdict `clean` means no historical record is affected.
   Verdict `review` means some are. Old roots still do not move, because a rule applies
   only from its epoch, but read what each rule now refuses. EVM-signed records are
   listed: wallets that signed that way must sign again once the typed epoch has
   passed.
3. **Set the constants.** Set the ones the report names, in the files it names
   (`objectvm/src/lib.rs`, `objectvm/src/typed.rs`, `objectvm/src/witness.rs`,
   `zynzapd/src/object_ingress.rs`). Update the tests that pin them to `u64::MAX`, run
   `cargo test -p objectvm -p zynzapd`, and commit.
4. **Install.** Run `ops/infra-rollout.sh 5 <net> --execute`. Pass
   `--findings-reviewed` if the verdict was `review`. The script then:
   - reads the constants from the uploaded build (`zyn-activation-scan consts`) and
     refuses if they differ from the proposal;
   - refuses an epoch less than 12 h away;
   - refuses if the bridge cursor is past the height;
   - on mainnet, refuses a build that would change testnet's constants.
5. **Confirm.** After the epoch has passed, run `ops/infra-rollout.sh 5c <net> --execute`.

**Replicas go first, without exception.** A replica still on the old build after the
epoch would refuse every block the new rules shape differently. Under the typed rule it
would also refuse a new EVM signature.

## Rolling back

- **Automatically.** A failed gate restores its phase: env file and binary from
  `.bak-<stamp>`, or removal of the `zz-zyn-rollout.conf` drop-in, then a restart. The
  state log says `restored`.
- **By hand, for one unit.**
  ```
  install -m 755 <bin>.bak-<stamp> <bin>
  cat <envfile>.bak-<stamp> > <envfile>
  systemctl restart <unit>
  ```
  If the unit was split onto its own binary, remove
  `/etc/systemd/system/<unit>.service.d/zz-zyn-rollout.conf`, run
  `systemctl daemon-reload`, and restart it.
- **Spend policy.** Go back to observe with `ZYN_CUSTODY_BLIND=allow`. No key or
  address changes. Never delete `outflow.jsonl`: a missing ledger is refused, and
  starting a new one forgets what was signed. Restore it from the backup instead.
- **Phase 5 before its epoch.** Roll back like any other phase: the sequencer first,
  then the followers.
- **Phase 5 after its epoch.** Do not roll the binaries back. An old binary disagrees
  with blocks sealed under the new rules. Fix the problem in a new build.
- **Alerts.** `alerts-off` stops the relay and the watchers and removes the drop-ins.

## Not in this rollout

These are later steps, and optional:

- **The Nap release with typed approval cards** (branch `infra-wallet-view-nap`) is a
  separate Nap deploy. Ship it after `5c`, so that EVM wallets sign the rendering the
  chain checks.
- **The witness daemon (`zyn-witness`) and `ops/witness-roots.sh`.** Offline payments
  stay off (`*_WITNESS_FROM` = `u64::MAX`) until you decide who runs witnesses and who
  bonds them.
- **The standby's own tunnels (`ops/standby-tunnels.sh`) and the standby box.** This
  rollout makes promotion possible: fencing, attest keys and the backup. Promotion
  itself is RUNBOOK §5h-bis.
- **The outside verifier (`ops/verifier/`) and the independent custodian package
  (`ops/custodian/`).**
- **Other custodian units on the same hosts**, such as the treasury custodian and the
  BTC custodians. They keep the binary they run today, and the split install leaves
  them alone. A mainnet treasury share upgraded later needs `ZYN_TREASURY_POLICY` and
  the replica keys.
- **The bridges' own upgrades, and `ops/harden-hosts.sh`.** These are yours.
- **`receipts_json`** on the node needs no step.

## Testing the scripts

```
bash ops/tests/infra-rollout.test.sh
```

The test puts stand-ins for ssh, scp and cargo first on `PATH`, so nothing can reach a
host. The ssh stand-in records what each host would be sent and answers from
`ops/tests/fixture.sh`. The test checks:

- the exact env each unit gets, and the order of the hosts;
- the WSL upload path;
- the restore order when a gate fails;
- refusals of mainnet phases before testnet;
- refusals of the unsafe overrides, a SOL share on mainnet, a replica with nowhere to
  publish, a build without the proposal's constants and an epoch too near;
- that no unit keeps the ledger init switch after any phase;
- that names, numbers and addresses a host prints are never used as paths or
  evaluated.
