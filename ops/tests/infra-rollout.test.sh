#!/usr/bin/env bash
# Tests for ops/infra-rollout.sh and ops/infra-activation-scan.sh, with no
# real ssh anywhere: ssh, scp and cargo are stand-ins on PATH (fake-ssh
# records what each host would be sent and answers from fixture.sh).
#
#   bash ops/tests/infra-rollout.test.sh
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/zyn-rollout-test.XXXXXX")
trap '[ -n "${KEEP:-}" ] || rm -rf "$work"' EXIT
pass=0 failn=0
ok() { pass=$((pass + 1)); printf '  ok   %s\n' "$1"; }
no() { failn=$((failn + 1)); printf '  FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '%s\n' "$2" | sed 's/^/       /' | head -30; }
expect() { if eval "$2"; then ok "$1"; else no "$1" "${3:-}"; fi; }

# ---- a sandbox: a git repo holding the scripts, fakes first on PATH
sb=$work/repo
mkdir -p "$sb/ops/lib" "$sb/ops/tests" "$sb/ops/backup" "$work/bin" "$work/home"
cp "$repo/ops/infra-rollout.sh" "$repo/ops/infra-activation-scan.sh" "$repo/ops/alerts-setup.sh" "$sb/ops/"
cp "$repo/ops/lib/infra-rollout-lib.sh" "$sb/ops/lib/"
cp "$repo/ops/backup/zyn-backup" "$repo/ops/backup/zyn-backup@.service" "$repo/ops/backup/zyn-backup@.timer" "$sb/ops/backup/"
# zyn-restore itself is tested by the operators stream; here a stand-in that records its call.
cat > "$sb/ops/backup/zyn-restore" <<'EOF'
#!/usr/bin/env bash
printf 'zyn-restore\t%s\n' "$*" >> "$FAKE_DIR/restore.log"
st=""; while [ $# -gt 0 ]; do [ "$1" = --stage ] && st=$2; shift; done
[ -n "${RESTORE_FAILS:-}" ] && exit 1
mkdir -p "$st/data" && : > "$st/data/notes-212-orchard.tree"
EOF
( cd "$sb" && git init -q && git -c user.email=t@t -c user.name=t add -A && git -c user.email=t@t -c user.name=t commit -qm sandbox )
cp "$here/fake-ssh" "$work/bin/ssh"
cat > "$work/bin/scp" <<'EOF'
#!/usr/bin/env bash
printf 'scp\t%s\n' "${*: -2}" >> "$FAKE_DIR/scp.log"
EOF
cat > "$work/bin/cargo" <<'EOF'
#!/usr/bin/env bash
# fake cargo zigbuild: writes a stand-in file for every --bin of --target
t="" bins=""
while [ $# -gt 0 ]; do case $1 in --target) t=$2; shift ;; --bin) bins="$bins $2"; shift ;; esac; shift; done
printf 'cargo\t%s\t%s\n' "$t" "$bins" >> "$FAKE_DIR/cargo.log"
for b in $bins; do mkdir -p "target/$t/release"; printf 'fake %s %s\n' "$b" "$t" > "target/$t/release/$b"; chmod +x "target/$t/release/$b"; done
EOF
chmod +x "$work/bin/"*
export PATH="$work/bin:$PATH" HOME="$work/home" FAKE_FIXTURE="$here/fixture.sh" POLL_SECS=0
unset ZYN_SSH ZYN_SCP ZYN_CARGO YES

# fresh <name>: a new fake-ssh log and state dir for one scenario
fresh() {
  export FAKE_DIR=$work/fake-$1 ZYN_ROLLOUT_STATE=$work/state-$1
  rm -rf "$FAKE_DIR"; mkdir -p "$FAKE_DIR" "$ZYN_ROLLOUT_STATE"; : > "$FAKE_DIR/log"
}
INIT_LEFT=""
run() {
  ( cd "$sb" && bash ops/infra-rollout.sh "$@" ) > "$FAKE_DIR/out" 2>&1; echo $? > "$FAKE_DIR/rc"
  # After every run, finished or stopped: no unit's env file keeps the ledger init switch.
  local left
  left=$(cd "$FAKE_DIR" && ls init.* 2>/dev/null | grep -vE '\.(set|unset)$' || true)
  [ -z "$left" ] || INIT_LEFT="$INIT_LEFT [$*: $left]"
}
rc() { cat "$FAKE_DIR/rc"; }
out() { cat "$FAKE_DIR/out"; }
tags() { cut -f2 "$FAKE_DIR/log"; }
calls_with() { grep -F -- "$1" "$FAKE_DIR/log" || true; }
fence() { printf '%s\n' "$(printf 'f0%.0s' $(seq 32))" > "$ZYN_ROLLOUT_STATE/fence-$1.pub"; }
RO_TAGS=" probe-unit host-facts seq-health scan-agrees replica-gate mirror-gate custodian-files log-wait zcash-facts log-count mirror-file backup-env-check env-has "
# The tags of scripts that reached a host and are not read-only (bash 3.2
# cannot parse a case inside $( ), hence a function).
mutating_tags() {
  local t
  while read -r t; do
    case "$RO_TAGS" in *" $t "*) ;; *) echo "$t" ;; esac
  done
}

echo "== syntax"
for f in ops/infra-rollout.sh ops/infra-activation-scan.sh ops/lib/infra-rollout-lib.sh ops/tests/fake-ssh ops/tests/fixture.sh ops/tests/infra-rollout.test.sh; do
  expect "bash -n $f" "bash -n '$repo/$f'"
done
( cd "$repo" && bash -c '. ops/lib/infra-rollout-lib.sh; for v in $(compgen -v R_); do printf "%s\n" "${!v}" | bash -n || { echo "$v does not parse"; exit 1; }; [ -n "$(tag_of "${!v}")" ] || { echo "$v has no tag"; exit 1; }; done' ) \
  && ok "every remote script parses and carries a tag" || no "remote scripts parse"
if command -v shellcheck >/dev/null; then
  expect "shellcheck" "shellcheck -S warning -x '$repo/ops/infra-rollout.sh' '$repo/ops/infra-activation-scan.sh' '$repo/ops/lib/infra-rollout-lib.sh' >/dev/null"
else
  echo "  --   shellcheck is not installed; skipped"
fi

echo "== a dry run changes nothing, on every phase"
for net in testnet mainnet; do
  for ph in 0 1 2 2air 2e 3 3b 4 5 5c; do
    [ "$net" = testnet ] && [ "$ph" = 2air ] && continue
    fresh "dry-$net-$ph"; fence "$net"
    if [ "$ph" = 5 ]; then printf 'format=1\nchain=%s\nverdict=clean\nassumed_epoch_secs=2\n%s_HARDENING_FROM=900000\n%s_EXIT_RULES_FROM=900000\n%s_WITNESS_FROM=18446744073709551615\n' \
      "$([ $net = testnet ] && echo 212 || echo 26460)" "$(echo $net | tr a-z A-Z)" "$(echo $net | tr a-z A-Z)" "$(echo $net | tr a-z A-Z)" > "$ZYN_ROLLOUT_STATE/proposal-$net.txt"; fi
    run "$ph" "$net"
    bad=$(tags | mutating_tags | sort -u | tr '\n' ' ')
    expect "dry run $ph $net: exit 0, only read-only scripts reached a host" "[ \"\$(rc)\" = 0 ] && [ -z '$bad' ] && [ ! -s \"\$FAKE_DIR/scp.log\" ] && [ ! -s \"\$FAKE_DIR/cargo.log\" ]" "rc=$(rc) mutating: $bad
$(out | tail -15)"
    expect "dry run $ph $net: says it is one, and writes no state" "grep -q 'DRY RUN' \"\$FAKE_DIR/out\" && [ ! -f \"\$ZYN_ROLLOUT_STATE/state.log\" ]"
  done
done

echo "== the dry run of phase 2 shows what each host would get, and the restore order"
fresh dry2; fence testnet; run 2 testnet
o=$(out)
expect "custodians in order, then the coordinator" "grep '\[dry-run\] .*: apply zyn-' <<<\"\$o\" | sed 's/.*apply \(zyn-[a-z-]*\).*/\1/' | tr '\n' ' ' | grep -q '^zyn-custodian zyn-custodian-testnet zyn-custodian zyn-object-node \$'" "$(grep 'apply zyn-' <<<"$o")"
expect "custodian env: CU-2 and the observe policy" "grep -q 'env-stage .*ZYN_CUSTODY_COORDINATORS=.*ZYN_CUSTODY_CHAIN=212 ZYN_CUSTODY_POLICY=observe ZYN_CUSTODY_VAULT_FVK=/var/zyn/zyn-custodian/viewing.hex ZYN_CUSTODY_MAX_TX_ZAT=100000000' <<<\"\$o\""
expect "a first start inits the ledger" "grep -q 'ZYN_CUSTODY_LEDGER_INIT=yes' <<<\"\$o\""
expect "the node gets the key, the chain, pinned custodians and spend ops" "grep -q 'env-stage .*ZYN_CUSTODY_CLIENT_KEY=/etc/zyn/custody-client.key ZYN_CUSTODY_CHAIN=212 ZYN_CUSTODIANS=.*ZYN_CUSTODY_SPEND_OPS=on' <<<\"\$o\""
expect "the restore plan runs backwards" "grep 'restore zyn-' <<<\"\$o\" | sed 's/.*restore //' | tr '\n' ' ' | grep -q '^zyn-object-node zyn-custodian zyn-custodian-testnet zyn-custodian \$'" "$(grep 'restore' <<<"$o")"
expect "the unsafe override is never set" "! grep -q 'ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=' <<<\"\$o\""
expect "the testnet signing round is a gate" "grep -q 'an anchor signs and is broadcast' <<<\"\$o\""

echo "== mainnet refuses what testnet has not passed"
fresh refuse; fence mainnet
run 0 mainnet --execute --yes
expect "mainnet phase 0 runs (read-only checks, backups)" "[ \"\$(rc)\" = 0 ] && grep -q 'mainnet 0 passed' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(out | tail -5)"
: > "$FAKE_DIR/log"
run 1 mainnet --execute --yes
expect "mainnet phase 1 without testnet phase 1: refused, nothing sent but reads" "[ \"\$(rc)\" != 0 ] && grep -q 'testnet has not passed phase 1' \"\$FAKE_DIR/out\" && ! tags | grep -qE 'apply|env-stage|backup|keygen'" "$(out | tail -5)"
run 2 testnet --execute --yes
expect "a phase without its predecessor is refused" "[ \"\$(rc)\" != 0 ] && grep -q 'phase 0 has not passed on testnet' \"\$FAKE_DIR/out\""

echo "== testnet, phases 0 to 3, executed against the fakes"
fresh tn; fence testnet
run 0 testnet --execute --yes
expect "phase 0 passes and takes a backup on every host" "[ \"\$(rc)\" = 0 ] && [ \"\$(calls_with backup | cut -f1 | sort -u | wc -l | tr -d ' ')\" = 3 ]" "$(out | tail -8)"
run 1 testnet --execute --yes
expect "phase 1: the mirror before the replica" "[ \"\$(rc)\" = 0 ] && grep apply-start \"\$FAKE_DIR/log\" | cut -f4 | sed 's/.*apply-\(zyn-[a-z-]*\)-[0-9].*/\1/' | tr '\n' ' ' | grep -q '^zyn-mirror zyn-object-replica \$'" "$(out | tail -8)"
expect "phase 1: the replica gets ZYN_REPLICA_DIR, the fence keys and an attest key made on its host" "calls_with env-stage | grep -q 'ZYN_REPLICA_DIR=/var/lib/zyn/replica-212 ZYN_FENCE_KEYS=f0f0.* ZYN_REPLICA_ATTEST_KEY=/etc/zyn/replica-attest-212-zyn-object-replica.key' && calls_with keygen | grep -q '^root@95.111.240.24.*zyn-standby'"
expect "phase 1: the attestation must reach the mirror, and the replica's key is recorded" "calls_with mirror-file | grep -q 'chain-212/attest/0123' && grep -q 'testnet 1 passed .*replica_keys=0123456789abcdef' \"\$ZYN_ROLLOUT_STATE/state.log\""
: > "$FAKE_DIR/log"; : > "$FAKE_DIR/scp.log"
run 2 testnet --execute --yes
o=$(out)
expect "phase 2 passes" "[ \"\$(rc)\" = 0 ] && grep -q 'testnet 2 passed' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(tail -15 <<<"$o")"
order=$(grep -P '\tapply-start\t' "$FAKE_DIR/log" 2>/dev/null || grep "$(printf '\t')apply-start$(printf '\t')" "$FAKE_DIR/log")
expect "phase 2: hetzner, contabo, wsl, then the node" "[ \"\$(cut -f1 <<<\"\$order\" | tr '\n' ' ')\" = 'root@168.119.53.39 root@95.111.240.24 wsl:tobia@192.168.1.21 root@168.119.53.39 ' ]" "$order"
expect "phase 2: the WSL upload goes to the user's profile and is taken by name" "grep -q 'tobia@192.168.1.21:zyn-rollout-upload.bin' \"\$FAKE_DIR/scp.log\" && calls_with wsl-take | grep -q '^wsl:tobia@192.168.1.21'"
expect "phase 2: each custodian's share files go to 0600 first" "[ \"\$(calls_with chmod-shares | wc -l | tr -d ' ')\" = 3 ]"
pin=$(printf 'a1%.0s' $(seq 32)); pin2=$(printf 'b2%.0s' $(seq 32)); pin3=$(printf 'c3%.0s' $(seq 32))
expect "phase 2: every address pinned to the share that answers there" "calls_with env-stage | tr -d '\\\\' | grep -q \"ZYN_CUSTODIANS=127.0.0.1:8210@$pin,127.0.0.1:8311@$pin2,127.0.0.1:8411@$pin3\""
expect "phase 2: custodians trust the recorded replica key, all of them, and check the fence" "[ \"\$(calls_with env-stage | grep 'ZYN_CUSTODY_POLICY=observe' | grep -c 'ZYN_CUSTODY_REPLICA_KEYS=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef ZYN_CUSTODY_REPLICA_QUORUM=1 ZYN_FENCE_KEYS=f0f0')\" = 3 ]"
expect "phase 2: the custodian beside the replica reads its attestation file" "calls_with env-stage | grep '^root@95.111.240.24' | grep -q 'ZYN_CUSTODY_ATTESTATIONS=/var/lib/zyn/replica-212/chain-212.exits.att' && ! calls_with env-stage | grep '^root@168.119.53.39' | grep -q ATTESTATIONS"
expect "phase 2: the node trusts the same replica keys" "calls_with env-stage | grep 'ZYN_CUSTODY_CLIENT_KEY' | grep -q 'ZYN_CUSTODY_REPLICA_KEYS=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef ZYN_CUSTODY_REPLICA_QUORUM=1'"
expect "phase 2: the round-one check runs as the coordinator" "calls_with custody-check | grep -v -- --who | grep -q 'zyn-object-node'"
expect "phase 2: LEDGER_INIT is unset after the first start" "[ \"\$(calls_with env-edit | grep -c -- '-ZYN_CUSTODY_LEDGER_INIT')\" = 3 ]"
expect "phase 2: no call ever sets the unsafe override" "! grep -rq 'ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=yes' \"\$FAKE_DIR/calls\" && ! grep -q 'UNSAFE_BLIND_MAINNET=' \"\$FAKE_DIR/log\""
expect "phase 2: the staged binaries are checked by sha256 on the host" "[ \"\$(calls_with sha-check | wc -l)\" -ge 3 ]"
run 3 testnet --execute --yes
expect "phase 3: ZynScan replays first, then the node gets fencing, then ZynScan" "[ \"\$(rc)\" = 0 ] && calls_with env-stage | grep -q 'ZYN_FENCE_KEYS=f0f0.* ZYN_FENCE_LEASE_SECS=120' && tags | grep -n 'scan-preflight' >/dev/null" "$(out | tail -8)"

: > "$FAKE_DIR/log"
NO_BACKUP_ENV=1 run 3b testnet --execute --yes
expect "phase 3b refuses without a filled, owner-only backup env on the host" "[ \"\$(rc)\" != 0 ] && grep -q 'backup.env.example' \"\$FAKE_DIR/out\" && ! tags | grep -q install-backup"
run 3b testnet --execute --yes
expect "phase 3b without the offline key: installs, takes a backup, but does not pass" "[ \"\$(rc)\" != 0 ] && grep -q 'testnet 3b installed' \"\$ZYN_ROLLOUT_STATE/state.log\" && ! grep -q 'testnet 3b passed' \"\$ZYN_ROLLOUT_STATE/state.log\""
echo key > "$work/offline.key"
RESTORE_FAILS=1 run 3b testnet --execute --yes --backup-from scp:me@nas:/b --backup-identity "$work/offline.key"
expect "phase 3b: a backup that does not open is a failure" "[ \"\$(rc)\" != 0 ] && grep -q 'testnet 3b failed' \"\$ZYN_ROLLOUT_STATE/state.log\""
run 3b testnet --execute --yes --backup-from scp:me@nas:/b --backup-identity "$work/offline.key"
expect "phase 3b: the backup the host sent opens here with the offline key" "[ \"\$(rc)\" = 0 ] && grep -q -- '--from scp:me@nas:/b/zyn-backup-212-20261108T120000Z.zsl --identity' \"\$FAKE_DIR/restore.log\" && grep -q 'testnet 3b passed' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(out | tail -5)"

echo "== the spend policy to enforce (2e)"
fresh enf; cp "$work/state-tn/"* "$ZYN_ROLLOUT_STATE/"
# phase 2 ran more than ENFORCE_AFTER_DAYS ago
sed 's/^[0-9-]*T[0-9:]*Z \(testnet 2 passed\)/2026-10-01T00:00:00Z \1/' "$work/state-tn/state.log" > "$ZYN_ROLLOUT_STATE/state.log"
run 2e testnet --execute --yes
expect "2e with no outflow ledger on a custodian: refused, it never makes one afresh" "[ \"\$(rc)\" != 0 ] && grep -q 'no outflow ledger' \"\$FAKE_DIR/out\" && ! calls_with env-stage | grep -q 'LEDGER_INIT=yes'" "$(out | tail -4)"
LEDGER_PRESENT=1 run 2e testnet --execute --yes
expect "2e: enforce on every custodian, the init switch always unset, never set" "[ \"\$(rc)\" = 0 ] && [ \"\$(calls_with env-stage | grep -c 'ZYN_CUSTODY_POLICY=enforce.*-ZYN_CUSTODY_BLIND -ZYN_CUSTODY_LEDGER_INIT')\" = 3 ] && ! calls_with env-stage | grep -q 'LEDGER_INIT=yes'" "$(out | tail -6)"

echo "== values a host prints are never trusted as paths, numbers or addresses"
fresh hostile; cp "$work/state-tn/"* "$ZYN_ROLLOUT_STATE/"
grep -v ' testnet 3b ' "$work/state-tn/state.log" > "$ZYN_ROLLOUT_STATE/state.log"
for evil in '../../.ssh/authorized_keys' 'zyn-backup-212-20261108T120000Z.zsl/../../x' 'zyn-backup-26460-20261108T120000Z.zsl' '/etc/passwd'; do
  rm -f "$FAKE_DIR/restore.log"
  HOSTILE_NAME=$evil run 3b testnet --execute --yes --backup-from scp:me@nas:/b --backup-identity "$work/offline.key"
  expect "a backup named '$evil' by the host: refused, nothing fetched, the timer off" "[ \"\$(rc)\" != 0 ] && [ ! -s \"\$FAKE_DIR/restore.log\" ] && grep -q 'not zyn-backup' \"\$FAKE_DIR/out\" && tags | grep -q backup-off"
done
expect "no hostile name reached the state file" "! grep -q 'ssh\\|passwd\\|\\.\\./' \"\$ZYN_ROLLOUT_STATE/state.log\""
HOSTILE_NUM='a[$(touch "$work/pwned")]' run 0 testnet
expect "a clock printed as shell arithmetic is not evaluated" "[ ! -e \"\$work/pwned\" ]"
HOSTILE_DATA='/var/lib/x;touch /tmp/p' run 0 testnet
expect "a data directory that is not a plain path is not used" "grep -q 'FAIL  its data directory' \"\$FAKE_DIR/out\""
fresh hostaddr; cp "$work/state-tn/"* "$ZYN_ROLLOUT_STATE/"; grep -v ' testnet 2 \| testnet 3' "$work/state-tn/state.log" > "$ZYN_ROLLOUT_STATE/state.log"
HOSTILE_ADDR='127.0.0.1:8210,$(id):1,127.0.0.1:8411' run 2 testnet --execute --yes
expect "a custodian address that is not host:port stops phase 2 and restores it" "[ \"\$(rc)\" != 0 ] && grep -q 'not host:port' \"\$FAKE_DIR/out\" && tags | grep -q restore-unit"

echo "== a failed gate restores the phase"
cp -r "$work/state-tn" "$work/state-tn-after3"
for scen in second-custodian coordinator who; do
  fresh "fail-$scen"; cp "$work/state-tn-after3/"* "$ZYN_ROLLOUT_STATE/"
  # Phase 2 has passed in this state: drop it so the phase runs again.
  grep -v ' testnet 2 \| testnet 3 ' "$work/state-tn-after3/state.log" > "$ZYN_ROLLOUT_STATE/state.log"
  case $scen in
    second-custodian) FAIL_UNIT=zyn-custodian-testnet run 2 testnet --execute --yes ;;
    coordinator) FAIL_UNIT=zyn-object-node run 2 testnet --execute --yes ;;
    who) WHO_BAD=1 run 2 testnet --execute --yes ;;
  esac
  restored=$(calls_with restore-unit | awk -F'\t' '{print $1" "$3}' | sed "s/ '\{0,1\}\(zyn-[a-z-]*\).*/ \1/")
  case $scen in
    second-custodian) want="root@168.119.53.39 zyn-custodian" ;;
    coordinator|who) want="wsl:tobia@192.168.1.21 zyn-custodian
root@95.111.240.24 zyn-custodian-testnet
root@168.119.53.39 zyn-custodian" ;;
  esac
  expect "$scen fails: stops, restores what it changed in reverse, records it" "[ \"\$(rc)\" != 0 ] && [ \"\$restored\" = \"\$want\" ] && grep -q 'testnet 2 restored' \"\$ZYN_ROLLOUT_STATE/state.log\"" "rc=$(rc)
restored:
$restored
$(out | tail -6)"
done

echo "== mainnet phase 2 after testnet: the Air by hand, two shares by script"
fresh mn; fence mainnet
sed 's/ testnet / mainnet /' "$work/state-tn-after3/state.log" | grep ' mainnet [01] ' > "$ZYN_ROLLOUT_STATE/state.log"
cat "$work/state-tn-after3/state.log" >> "$ZYN_ROLLOUT_STATE/state.log"
run 2 mainnet --execute --yes
o=$(out)
expect "mainnet phase 2 passes with the Air pending" "[ \"\$(rc)\" = 0 ] && grep -q 'mainnet 2 passed .*air=pending' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(tail -12 <<<"$o")"
expect "mainnet phase 2: Hetzner 01, then Windows 03, then the coordinator on Contabo" "[ \"\$(grep \"\$(printf '\t')apply-start\" \"\$FAKE_DIR/log\" | cut -f1 | tr '\n' ' ')\" = 'root@168.119.53.39 wsl:tobia@192.168.1.21 root@95.111.240.24 ' ]"
expect "mainnet phase 2: the Air is pinned to share 2 and its steps are printed" "calls_with env-stage | grep -q '127.0.0.1:8213@2' && grep -q 'The Air (share 02' <<<\"\$o\" && grep -q 'ZYN_CUSTODY_CHAIN=26460' <<<\"\$o\""
expect "mainnet phase 2: the custodians' chain is 26460" "[ \"\$(calls_with env-stage | grep -c 'ZYN_CUSTODY_CHAIN=26460')\" = 3 ]"
expect "mainnet phase 2: only WSL's custodian gets the Zcash view and its replica's attestations" "calls_with env-stage | grep '^wsl:' | grep 'ZYN_CUSTODY_POLICY' | grep -q 'ZYN_CUSTODY_ZEBRA=127.0.0.1:8232 ZYN_CUSTODY_ATTESTATIONS=/var/lib/zyn/replica-26460/chain-26460.exits.att' && ! calls_with env-stage | grep '^root@168' | grep -q ZYN_CUSTODY_ZEBRA"
expect "mainnet phase 2: one replica beside a share is flagged" "grep -q 'Add a replica on another share host' <<<\"\$o\""
expect "mainnet phase 2: never the unsafe override, never a round two" "! grep -q 'UNSAFE_BLIND_MAINNET=' \"\$FAKE_DIR/log\" && ! grep -rq 'round2\|OP_ROUND2' \"\$FAKE_DIR/calls\""

echo "== round 2: what the rollout refuses to start"
fresh sol; cp "$ZYN_ROLLOUT_STATE/../state-mn/"* "$ZYN_ROLLOUT_STATE/"
grep -v ' mainnet 2 ' "$work/state-mn/state.log" > "$ZYN_ROLLOUT_STATE/state.log"
SOL_SHARE=1 run 2 mainnet --execute --yes
expect "a mainnet custodian that also holds a SOL share: refused before anything changes" "[ \"\$(rc)\" != 0 ] && grep -q 'also holds a SOL or BTC share' \"\$FAKE_DIR/out\" && ! tags | grep -qE 'apply-start|env-stage|chmod-shares'" "$(out | tail -4)"
SOL_SHARE=1 run 0 mainnet
expect "and phase 0 says so" "grep -q 'FAIL  mainnet\|FAIL  hetzner:zyn-custodian-main also holds' \"\$FAKE_DIR/out\""
fresh noatt; cp "$work/state-tn/"* "$ZYN_ROLLOUT_STATE/"; grep ' testnet 0 ' "$work/state-tn/state.log" > "$ZYN_ROLLOUT_STATE/state.log"
NO_ATTEST_MIRRORS=1 run 1 testnet --execute --yes
expect "a replica with nowhere to publish attestations: phase 1 refuses" "[ \"\$(rc)\" != 0 ] && grep -q 'has no ZYN_REPLICA_ATTEST_MIRRORS' \"\$FAKE_DIR/out\" && ! tags | grep -q apply-start" "$(out | tail -4)"

echo "== phase 5: the build must carry the proposal, and the epoch must be far"
prop() { printf 'format=1\nchain=212\nverdict=%s\nassumed_epoch_secs=2\nTESTNET_HARDENING_FROM=%s\nTESTNET_EXIT_RULES_FROM=%s\nTESTNET_WITNESS_FROM=18446744073709551615\nTESTNET_OUTPUT_REFS_FROM=3700000\n' "$1" "$2" "$2" > "$ZYN_ROLLOUT_STATE/proposal-testnet.txt"; }
fresh p5; cp "$work/state-tn-after3/"* "$ZYN_ROLLOUT_STATE/"
prop clean 900000
CONSTS_E=800000 CONSTS_H=3700000 run 5 testnet --execute --yes
expect "a build without the proposal's constants is refused before any change" "[ \"\$(rc)\" != 0 ] && grep -q 'the build has TESTNET_HARDENING_FROM=800000' \"\$FAKE_DIR/out\" && ! tags | grep -q apply" "$(out | tail -4)"
prop clean 5100
CONSTS_E=5100 CONSTS_H=3700000 run 5 testnet --execute --yes
expect "an epoch too near is refused" "[ \"\$(rc)\" != 0 ] && grep -q 'under 12 h' \"\$FAKE_DIR/out\" && ! tags | grep -q apply" "$(out | tail -4)"
prop review 900000
CONSTS_E=900000 CONSTS_H=3700000 run 5 testnet --execute --yes
expect "a proposal with findings needs --findings-reviewed" "[ \"\$(rc)\" != 0 ] && grep -q 'findings-reviewed' \"\$FAKE_DIR/out\""
prop clean 900000; echo 'TESTNET_TYPED_FROM=900000' >> "$ZYN_ROLLOUT_STATE/proposal-testnet.txt"
CONSTS_E=900000 CONSTS_H=3700000 run 5 testnet --execute --yes
expect "a build without the typed-rendering epoch the proposal names is refused" "[ \"\$(rc)\" != 0 ] && grep -q 'TESTNET_TYPED_FROM' \"\$FAKE_DIR/out\" && ! tags | grep -q apply"
prop clean 900000; echo 'TESTNET_TYPED_FROM=900000' >> "$ZYN_ROLLOUT_STATE/proposal-testnet.txt"; : > "$FAKE_DIR/log"
export CONSTS_T=900000
CONSTS_E=900000 CONSTS_H=3700000 run 5 testnet --execute --yes
expect "a matching build installs: replicas, ZynScan, the sequencer last" "[ \"\$(rc)\" = 0 ] && [ \"\$(grep \"\$(printf '\t')apply-start\" \"\$FAKE_DIR/log\" | cut -f4 | sed 's/.*apply-\(zyn[a-z-]*\)-[0-9].*/\1/' | tr '\n' ' ')\" = 'zyn-object-replica zynscan zyn-object-node ' ] && grep -q 'testnet 5 installed commit=[0-9a-f]* epoch=900000 TESTNET_HARDENING_FROM=900000 .*TESTNET_TYPED_FROM=900000' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(out | tail -8)
$(grep apply-start "$FAKE_DIR/log")"
unset CONSTS_T
TIP_EPOCH=5000 run 5c testnet --execute --yes
expect "5c before the epoch: not yet, nothing recorded" "[ \"\$(rc)\" = 3 ] && ! grep -q 'testnet 5c' \"\$ZYN_ROLLOUT_STATE/state.log\""
TIP_EPOCH=900100 run 5c testnet --execute --yes
expect "5c after the epoch: needs an anchor past it" "[ \"\$(rc)\" = 3 ]"
fresh p5m; cp "$work/state-p5/"* "$ZYN_ROLLOUT_STATE/"
grep ' testnet [0-3] passed' "$work/state-p5/state.log" | sed 's/ testnet / mainnet /' >> "$ZYN_ROLLOUT_STATE/state.log"
printf 'format=1\nchain=26460\nverdict=clean\nassumed_epoch_secs=2\nMAINNET_HARDENING_FROM=900000\nMAINNET_EXIT_RULES_FROM=900000\nMAINNET_WITNESS_FROM=18446744073709551615\n' > "$ZYN_ROLLOUT_STATE/proposal-mainnet.txt"
run 5 mainnet --execute --yes
expect "mainnet phase 5 without testnet 5c: refused" "[ \"\$(rc)\" != 0 ] && grep -q 'testnet has not passed phase 5c' \"\$FAKE_DIR/out\""

echo "== the activation scan wrapper"
fresh scan
( cd "$sb" && bash ops/infra-activation-scan.sh testnet ) > "$FAKE_DIR/out" 2>&1; echo $? > "$FAKE_DIR/rc"
expect "the scan's dry run only reads" "[ \"\$(rc)\" = 0 ] && ! tags | grep -qE 'run-scan|mkstage|cat-proposal' && grep -q 'run-scan' \"\$FAKE_DIR/out\"" "$(out | tail -5)"
( cd "$sb" && bash ops/infra-activation-scan.sh testnet --execute ) > "$FAKE_DIR/out" 2>&1; echo $? > "$FAKE_DIR/rc"
expect "the scan runs on the sequencer, checked against its anchor, and the proposal comes back" "[ \"\$(rc)\" = 0 ] && calls_with run-scan | grep -q \"4990:$(printf '0123456789abcdef%.0s' 1 2 3 4)\" && grep -q '^TESTNET_HARDENING_FROM=40000' \"\$ZYN_ROLLOUT_STATE/proposal-testnet.txt\"" "$(out | tail -5)"
( cd "$sb" && bash ops/infra-activation-scan.sh testnet --lead-hours 2 ) > "$FAKE_DIR/out" 2>&1
expect "a lead under a day is refused" "grep -q 'at least 24' \"\$FAKE_DIR/out\""

echo "== env-stage, run for real on a scratch file"
. "$repo/ops/lib/infra-rollout-lib.sh"
ef=$work/x.env
printf 'ZYN_A=1\nZYN_SECRET_TOKEN=hunter2\nZYN_CUSTODY_POLICY=off\n' > "$ef"; chmod 600 "$ef"
o=$(bash -c "set -- $(qargs "$ef" S1 ZYN_CUSTODY_POLICY=observe ZYN_NEW=a,b@1 -ZYN_A); $R_ENV_STAGE")
expect "env-stage sets, unsets and keeps the rest" "grep -q '^SET ZYN_CUSTODY_POLICY=observe' <<<\"\$o\" && grep -q '^UNSET ZYN_A' <<<\"\$o\" && grep -qx 'ZYN_SECRET_TOKEN=hunter2' '$ef.new-S1' && grep -qx 'ZYN_NEW=a,b@1' '$ef.new-S1' && ! grep -q '^ZYN_A=' '$ef.new-S1'" "$o"
expect "env-stage prints no value it did not set" "! grep -q hunter2 <<<\"\$o\""
expect "env-stage leaves the file itself alone" "grep -qx 'ZYN_CUSTODY_POLICY=off' '$ef'"
o=$(bash -c "set -- $(qargs "$ef" S2 ZYN_CUSTODY_POLICY=off); $R_ENV_STAGE")
expect "env-stage with nothing to change says so" "grep -q '^UNCHANGED' <<<\"\$o\" && [ ! -e '$ef.new-S2' ]"
o=$(bash -c "set -- $(qargs "$ef" S3 ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=yes-sign-anything-the-coordinator-sends)"'; '"$R_ENV_STAGE")
expect "env-stage refuses the unsafe override" "grep -q 'FAIL refusing' <<<\"\$o\" && [ ! -e '$ef.new-S3' ]"
o=$(bash -c "set -- $(qargs "$ef" S4 'ZYN_X=a b;rm')"'; '"$R_ENV_STAGE")
expect "env-stage refuses a value a shell could read twice" "grep -q 'FAIL bad value' <<<\"\$o\""
printf 'ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=yes-sign-anything-the-coordinator-sends\n' >> "$ef"
o=$(bash -c "set -- $(qargs "$ef" S5 ZYN_CUSTODY_POLICY=observe)"'; '"$R_ENV_STAGE")
expect "env-stage refuses a file that already runs blind" "grep -q 'FAIL .*sets ZYN_CUSTODY_UNSAFE_BLIND_MAINNET' <<<\"\$o\""

for k in ZYN_CUSTODY_UNSAFE_BLIND_TREASURY_MAINNET ZYN_CUSTODY_UNSAFE_BLIND_SOL_BTC_MAINNET; do
  o=$(bash -c "set -- $(qargs "$work/y.env" S6 "$k=yes-sign-anything-the-coordinator-sends")"'; '"$R_ENV_STAGE" 2>&1)
  expect "env-stage refuses $k" "grep -q 'FAIL' <<<\"\$o\""
done < <(printf 'ZYN_A=1\n' > "$work/y.env"; echo)

expect "no unit keeps ZYN_CUSTODY_LEDGER_INIT after any phase, passed or stopped" "[ -z \"\$INIT_LEFT\" ]" "$INIT_LEFT"
expect "phase 2 proves the switch is gone on each custodian it set it on (mainnet: two by script)" "[ \"\$(cut -f2 \"\$work/fake-mn/log\" | grep -c '^env-has$')\" = 2 ] && [ \"\$(cut -f2 \"\$work/fake-mn/log\" | grep -c '^env-edit$')\" = 2 ]"

echo
echo "$pass passed, $failn failed"
[ "$failn" = 0 ]
