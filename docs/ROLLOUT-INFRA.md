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

- **Testnet first, with the same commit.** A mainnet phase is refused until the
  same phase has passed on testnet with the same commit. That holds for phase 5
  and 5c too: mainnet's 5 and 5c need testnet's 5c of the same commit, so one
  activation commit carries both nets' constants (see phase 5). Results go in
  `~/.zyn-rollout/state.log`, one line per result.
- **Alerts before custody on mainnet.** Mainnet phase 2 runs the custodians with
  `ZYN_CUSTODY_UNSAFE_BLIND_MAINNET` for the observe week, so it is refused until
  phase 4 has passed on mainnet (Contabo's relay) and on testnet (Hetzner's relay,
  which carries the Hetzner custodian's alerts), and each test alert's code has been
  confirmed from your phone. Phase 4 now needs only phase 1.
- **The Air before anything relies on the vault again.** On mainnet, 2e, 3, 3b,
  5 and 5c need `2air` passed after the last phase 2, for the coordinator
  key that phase 2 made. Until then the vault has two working shares and no margin.
- **Each phase needs the one before it**, plus a phase 0 of this commit from the
  last 12 hours.
- **Gates after every step.** When a gate fails, the phase is put back in reverse
  order and recorded as `restored`.
- **A gate reads only what happened after its step.** Before a step a log gate
  follows, the script reads the host's clock (it waits a second, so no earlier
  line shares that second) and the gate reads `journalctl --since @<that>`, or
  the new invocation's own lines. An old anchor line in a week-old log never
  passes a gate.
- **Unknown is not clean.** A journal that cannot be read, that is volatile or
  rotated (no start line old enough), a missing bridge cursor or Zcash tip, a
  constant the script does not know: each refuses, never passes.
- **A unit is replaced on its host, detached.** The new binary is checked by sha256
  against your local build. The old binary and env file are kept as
  `<file>.bak-<stamp>`, and if the unit does not pass its gate, the host puts them
  back by itself. Each new file goes in by a rename, and is marked for the restore
  before it is touched, so a full disk leaves the old file or puts it back. If
  another unit runs the same binary, the new binary is installed beside it
  (`<bin>-<stamp>`) and only this unit is pointed at it, through the drop-in
  `zz-zyn-rollout.conf`. See "The detached apply" below.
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
   - A mainnet custodian now starts only with two replica keys at quorum two, or with
     `ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA` set. Before mainnet phase 2, add a second
     mainnet replica on another host (topology `REPLICAS`), so the quorum is 2.
   - Until you do, mainnet phases 2 and 2e refuse. To go on with the one replica, pass
     `--single-replica-mainnet` on each of those runs: the custodians then get
     `ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA` and log a WARNING at each start. Its meaning:
     that replica's host plus Contabo can invent exits up to the caps.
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
11. **Who signs an exit payment** (`POLICY_EXIT_SIGNERS`, set the same on the custodians
    and the node).
    - `all`, the default: every custodian signs each exit payment. An exit is then paid
      once even with Contabo and one custodian host taken. Exits wait while any
      custodian is down, the Air asleep included. Anchors are not affected.
    - `threshold`: the old 2-of-3. Exits keep flowing with one custodian down, but each
      exit can then be paid once per honest custodian (inside the caps).
12. **The anchors' own fee allowance** (`POLICY_MAX_ANCHOR_FEE_DAY_ZAT`, 0.05 ZEC per
    24 h). Anchor fees count only against it.
13. **The backup signing key** on the sequencer host (`zyn-seal signer-keygen <file>`,
    mode 600, named in `ZYN_BACKUP_SIGN_KEY`). Note its public half
    (`zyn-seal signer-pubkey <file>`) where you keep the offline key: phase 3b and a
    restore need it as `--backup-signer`.
14. **Not set by this script:** `ZYN_TREASURY_VIEWING_KEY` (a treasury share; unset means
    every Register needs an approval) and the `register_once_from` epoch.

## The order

| Phase | What | Downtime | Watch |
|---|---|---|---|
| `0` preflight | Checks binaries, sealing, books, ZynScan, replicas, mirrors, custodian files, clocks (within 30 s) and free disk (5 GB). `--execute` also takes owner-only backups under `/root` on every host (never a key share), and proves on each host that a transient unit started from an ended ssh session runs to its end. | none | every line `ok` |
| `1` followers | The mirror first, with `ZYN_FENCE_KEYS` (without them it writes no handoff); it refuses until you have put `ZYN_MIRROR_ATTEST_TOKEN` (a new secret, not the write token) in its env file by hand. Then each replica, with `ZYN_REPLICA_DIR`, `ZYN_FENCE_KEYS` and an attest key generated on its host; its `ZYN_REPLICA_ATTEST_MIRRORS` should carry the attest token. | a few seconds per unit; anchors retry | `verified through epoch`, the attestation on the mirror, no `DISAGREES` |
| `2` custody | Each custodian in turn (CU-2 env, shares to 0600, the observe policy, replica keys, fence keys, WSL's Zcash view), then the coordinator (pinned `ZYN_CUSTODIANS`, `SPEND_OPS=on`, the coordinator key owned by the node's user, the same replica keys). The ledger init switch is removed right after each first start, and the removal is checked. | **anchors and exits pause** from the second custodian until the coordinator is back, about 5 to 15 min; the node restarts in about a minute | `share zcash … serving on`, `answering only chain …`, the round-one check, an `anchor for epoch … broadcast` after the restart with no upgraded custodian failing a round (on mainnet the Air's failures are expected and ignored) |
| `2air` | Mainnet only: after you have done the Air by hand. A round-one check that all three custodians answer, then a real anchor in which none of the three fails a round. Changes nothing. | none | `3 of 3 committed`, then the anchor |
| `2e` enforce | At least 7 days after phase 2, on each custodian's own journal back to its observe start: no would-refuse line, no refusal, no blind signing outside this rollout's own checks, and anchors signed since phase 2. Then one custodian at a time: only while the threshold of the others answers, and each proven to sign a real anchor under enforce before the next. Each custodian must already have an outflow ledger; this phase never creates one. | each custodian restarts in a few seconds | `co-signed anchor … under enforce` (or, for the share the coordinator never picks for round two, two anchors whose spend round one it answered) |
| `3` sequencer | The new ZynScan replays on a spare port and must agree first. Then fencing on the node (term 0; `ZYN_FENCE_TERM` stays unset at term 0), then ZynScan. | node about 1 min; ZynScan page shows stale data while it replays | `fencing ON — term 0`, `zyn_status` term 0 with the fence held, ZynScan `agrees` |
| `3b` backup | `zyn-backup` plus its hourly timer on the sequencer host; its env needs `ZYN_BACKUP_SIGN_KEY`. One backup is taken, then opened here with the offline key, only if the host's signing key signed it (`--backup-signer`). | none | `zyn-backup: … sealed, sent to …`, the round trip |
| `4` alerts | `ops/alerts-setup.sh` for the net's host: `install`, `start`, `test`, `verify`. The test alert carries a code, which only the alert shows; run the phase again with `--alert-code <code>` once it reaches your phone. After phase 1; on mainnet before phase 2. | none; the drop-ins take effect when you restart the units | a test message arrives |
| `5` activate | The consensus build: every replica first, then ZynScan (replayed first), then the sequencer. | node about 1 min | build constants match the proposal; replicas and ZynScan agree |
| `5c` confirm | Once the activation epoch has passed and an anchor exists past it: ZynScan and every replica still agree. | none | `agrees`, `verified through` past the epoch |

Mainnet is done after testnet has passed each phase. The order, on each net:

**0 → 1 → 4 → 2 → 2air → 2e → 3 → 3b → 5 → 5c**

(2air is mainnet only. On testnet, 4 may also come later; mainnet's 2 needs both nets'
4 confirmed. 2e comes a week after that net's 2.)

```
ops/infra-rollout.sh 0 testnet --execute ; ops/infra-rollout.sh 1 testnet --execute
ops/infra-rollout.sh 4 testnet --execute
ops/infra-rollout.sh 4 testnet --execute --alert-code <the code in the test alert>
ops/infra-rollout.sh 2 testnet --execute
ops/infra-rollout.sh 0 mainnet --execute ; ops/infra-rollout.sh 1 mainnet --execute
ops/infra-rollout.sh 4 mainnet --execute
ops/infra-rollout.sh 4 mainnet --execute --alert-code <the code in the test alert>
ops/infra-rollout.sh 2 mainnet --execute --single-replica-mainnet   # until a second replica exists
# the Air by hand (phase 2 prints the steps), then:
ops/infra-rollout.sh 2air mainnet --execute
# a week after each net's phase 2:
ops/infra-rollout.sh 2e testnet --execute ; ops/infra-rollout.sh 2e mainnet --execute --single-replica-mainnet
… then 3, 3b, 5, 5c on testnet, and the same on mainnet …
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
  as the coordinator. Round two is never sent, so nothing is signed. The script
  records the time window of each such check: each custodian logs one "signing a
  blind request" line for it, which 2e does not count.
- **The real anchor.** Then it waits for an anchor broadcast after the coordinator's
  restart, reading only the new invocation's lines. A round failure of any custodian
  this script upgraded fails phase 2 at once. On mainnet the Air's failures are
  ignored here (it is still on its old binary and answers `unknown op`). Testnet
  fails without an anchor in 30 min. Mainnet waits an hour; with nothing to anchor it
  records `anchor=pending`, and `2air` waits for the real anchor.
- **The Air (mainnet share 02)** has no ssh from here. Phase 2 prints its steps: the
  build, the chmod, the env lines and the restart. Until you do them, the vault runs
  on Hetzner and WSL, and the script refuses 2e, 3, 3b, 5 and 5c. Then run
  `2air`: round one from all three, then a real anchor in which none fails a round.
  If the chain has nothing to anchor, `2air` stops and changes nothing; make a small
  deposit or wait, and run it again.

### The order the builds must go in

- **Mirrors first** (phase 1): they validate attestation files and serve the new
  `.leaves` files.
- **Then the replicas** (phase 1): attestations are now fixed-size v2, which old
  custodians and nodes cannot read.
- **Then the custodians and the node together** (phase 2, one window). They must all
  run this release before exits are paid with spend ops.
- **The node before any custodian enforces** (2e checks the node runs a build this
  rollout installed). Under enforce a custodian refuses an exit payment without its
  `ZYX` memo, which an older node never writes.
- `ZYN_CUSTODY_EXIT_SIGNERS` is the same on both sides (2e checks). If the node ran
  `threshold` against `all` custodians, every exit would be refused.

### The observe week on mainnet

On 26460 a custodian starts under observe only with
`ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=yes-sign-anything-the-coordinator-sends`. Observe
signs what it would refuse, which is no weaker than the blind signing it replaces, so
phase 2 sets it on the two mainnet custodians, and nowhere else. While it is set:
- an hourly timer on each host (`zyn-blind-watch@<unit>.timer`) logs an ALERT line
  and sends it through `zyn-alertctl` (alerts are in by then: mainnet phase 2 needs
  phase 4 confirmed on both nets). The Windows box has no relay of its own, so share
  03's alert stays a journal line there: read it, or watch it from Hetzner;
- phase 0 reports it as expected, and says so; any other unsafe override still fails.

Phase 2e takes it out with the switch to enforce, then proves it is gone from the env
file and from the running process, and stops the timer (which also stops by itself
once the line is gone). Set it the same way on the Air for its observe week, and take
it out when you set the Air to enforce.

### Phase 2e: enforce, one proven share at a time

The vault never has fewer than two shares that are known to sign.

- **The observe week, from each custodian's own journal.** From an hour before phase 2
  passed to now, each custodian's log must:
  - start under `spend policy observe`, and only so, at least 7 days ago (a volatile
    or rotated journal, or a restart that lost the old lines, has no such line: that
    is unknown, and refuses);
  - hold no `observe mode … would refuse` line and no `zyn-custodian: refused` line
    after the coordinator went to spend ops;
  - hold no `signing a blind request` line after that, except within a minute of one
    of this rollout's own round-one checks.

  The coordinator must have signed anchors since phase 2. The Air is not read from
  here: read its log by hand first.
- **Before each switch**, the other shares must answer: each share already switched
  in this run was proven, and each other one (the Air too) must answer round one as
  this coordinator. Fewer than the threshold stops 2e without restoring anything (the
  shares already on enforce were proven, and restarting them would take one more
  away).
- **After each switch**, a real anchor must be broadcast after it, with no round
  failure of this share or of any share switched before it, and this share's own log
  since the switch must show it starting under enforce, refusing nothing and signing
  nothing blind. It is proven when it logs `signed an anchor spend`. The coordinator
  always takes the lowest identifiers for round two, so one share is never picked
  while the others answer. That share is proven by the spend round one of two real
  anchors after the switch: the request its policy reads and admits. (`zyn-custody-check`
  cannot be used here: its round one is blind, which enforce refuses.)
- **No anchor in time** (30 min on testnet, 2 h on mainnet) is unproven: the share goes
  back to observe, with every share switched before it.

### The detached apply

Each unit is replaced by a script that runs on its host as a transient systemd unit
(`systemd-run --unit=zyn-rollout-apply-<unit>-<stamp> --collect`), not as a child of
the ssh session. A dropped ssh session, or `wsl.exe` returning on the Windows box,
does not stop it. Its arguments are written into the script, never put on the
`systemd-run` command line (systemd expands `%` and `$` there). The script asks the
host until that unit is no longer running, however long the gate takes. If the unit
ended and left no result, the apply is undone with the rest of the phase. If the host
says nothing for an hour past the gate's own time, the script stops: it does not
touch that unit (the host may still be finishing), it restores the rest, and it
tells you to wait until `systemctl is-active zyn-rollout-apply-<unit>-<stamp>` says
`inactive` and to read `/root/.zyn-rollout-apply-<unit>-<stamp>.sh.log`.

Phase 0 checks this on every host: it starts a transient unit that writes a file after
15 s, ends the session, and looks for the file from a new one. To check it by hand on
the Windows box:

```
ssh tobia@192.168.1.21 wsl -d zyn -u root -- systemd-run --unit=zyn-detach-test --collect /bin/sh -c "'sleep 60; date > /root/zyn-detach-test'"
# wait two minutes, with no wsl.exe session open
ssh tobia@192.168.1.21 wsl -d zyn -u root -- cat /root/zyn-detach-test
```

If the file is missing, the distro stopped when the session ended: keep it running
(as share 03 needs anyway) before any phase touches WSL.

### The backups phase 0 takes

They are owner-only tarballs under `/root/zyn-rollout-backup-<stamp>-<unit>.tgz` on
each host. They never hold a key share (`share-*.bin`; each share has its own paper
backup). The custodians' tarballs do hold `viewing.hex`, `public.bin` and the policy
files. Delete them once 2e has passed on that net. When CU-5 retires a vault, delete
them with its share directories.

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
   - reads every constant from the uploaded build (`zyn-activation-scan consts`).
     Each one of this net must be the proposal's, or `u64::MAX` where the proposal
     does not name it. A constant the script does not know refuses;
   - on testnet, refuses a mainnet constant that is not mainnet's proposal
     (`~/.zyn-rollout/proposal-mainnet.txt`), or `u64::MAX` without one;
   - on mainnet, refuses a build whose testnet constants are not the ones testnet
     was activated with;
   - refuses an epoch less than 12 h away;
   - for `OUTPUT_REFS_FROM`, reads the Zcash tip and the bridge cursor live on the
     sequencer host, and refuses if either cannot be read, or the height is not above
     both, or is under 12 h above the tip. It reads the cursor again just before the
     sequencer takes the build.

**The activation hold.** Before the first follower takes the build, the script puts the
proposal into the sequencer's data directory as `activation-proposal-<chain>.txt` and
checks its bytes there. A sequencer whose build lacks the proposal's constants (the
old one, or a wrong one) then seals nothing from epoch E−1 on, however fast epochs
run. The file comes out once the new sequencer is up, and with any restore of phase 5.
A proposal whose verdict is `partial` (the scan skipped history or did not reach the
node's epoch) is refused, `--findings-reviewed` or not, and so is one that was not
probed from genesis (`probe_from` other than 0).

**Epochs are never faster than 1 s.** The node now keeps a seal floor
(`zynzapd::epoch_floor`, 2 s of its own clock, at least 1 s of real time between
seals), so the scan's fastest-epoch estimate cannot be undercut.

**One activation commit for both nets.** Mainnet's phase 5 and 5c need testnet's 5c of
the same commit, so nothing reaches mainnet that testnet did not run first. Scan
mainnet first with a lead long enough for the whole testnet activation (for example
`ops/infra-activation-scan.sh mainnet --execute --lead-hours 240`), then scan
testnet, set both nets' constants in one commit, and run 5 and 5c on testnet, then
on mainnet. If the mainnet epoch has come too near by then, scan again and make a new
commit; testnet then runs it again first.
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
  bonds them. Witness devices need the updated `ops/witness-roots.sh`, which writes the
  `now <epoch> <secs>` line they read the chain's epoch from.
- **The standby's own tunnels (`ops/standby-tunnels.sh`) and the standby box.** This
  rollout makes promotion possible: fencing, attest keys and the backup. Promotion
  itself is RUNBOOK §5h-bis. On 26460 it now needs `ZYN_STANDBY_ROTATED_AT`, and waits
  at least the 600 s lease cap (the node refuses a longer `ZYN_FENCE_LEASE_SECS`).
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
host. The ssh stand-in records what each host is sent, then runs it, as the host
would, on a fake host (`ops/tests/fakehost`): a directory per host with stub
`systemctl`, `journalctl`, `curl`, `systemd-run`, `ss` and `wsl`, whose units,
journals, Zebra, ZynScan and custodians behave as the real ones log and answer.
`ops/tests/fixture.sh` seeds the hosts as they are before the rollout; after that only
the rollout's own remote scripts change them. No script is answered by its tag, so a
quoting slip or a gate that reads a stale log fails the test. To run the tests against
another checkout's scripts: `ROLLOUT_UNDER_TEST=<checkout> bash ops/tests/infra-rollout.test.sh`.
The test checks:

- the exact env each unit gets, and the order of the hosts;
- the WSL upload path;
- the restore order when a gate fails;
- refusals of mainnet phases before testnet;
- refusals of the unsafe overrides, a SOL share on mainnet, a replica with nowhere to
  publish, a build without the proposal's constants and an epoch too near;
- that no unit keeps the ledger init switch after any phase;
- that names, numbers and addresses a host prints are never used as paths or
  evaluated;
- every finding of the pre-rollout review (R-1 to R-14), each by a test that fails
  on the scripts before the fix.
