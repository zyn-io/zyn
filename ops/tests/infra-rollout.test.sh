#!/usr/bin/env bash
# Tests for ops/infra-rollout.sh, ops/infra-activation-scan.sh and the
# outside custodian's env check, with no real ssh anywhere. ssh, scp and cargo
# are stand-ins on PATH. The ssh stand-in (fake-ssh) records what each host is
# sent and then RUNS it, as `bash -s` would, on a fake host (ops/tests/fakehost):
# stub systemctl, journalctl, curl, systemd-run, ss and wsl over a directory
# per host, seeded by fixture.sh and changed only by the rollout's own remote
# scripts. No script is answered by its tag.
#
#   bash ops/tests/infra-rollout.test.sh
#   ROLLOUT_UNDER_TEST=<checkout> bash ops/tests/infra-rollout.test.sh
#       runs these tests against another checkout's scripts (to see which
#       fail before a fix); the harness itself is always this one.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
under=${ROLLOUT_UNDER_TEST:-$repo}
work=$(mktemp -d "${TMPDIR:-/tmp}/zyn-rollout-test.XXXXXX")
trap '[ -n "${KEEP:-}" ] || rm -rf "$work"' EXIT
pass=0 failn=0
ok() { pass=$((pass + 1)); printf '  ok   %s\n' "$1"; }
no() { failn=$((failn + 1)); printf '  FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '%s\n' "$2" | sed 's/^/       /' | head -30; }
expect() { if eval "$2"; then ok "$1"; else no "$1" "${3:-}"; fi; }

# ---- a sandbox: a git repo holding the scripts, fakes first on PATH
sb=$work/repo
mkdir -p "$sb/ops/lib" "$sb/ops/tests" "$sb/ops/backup" "$sb/ops/custodian" "$work/bin" "$work/home"
cp "$under/ops/infra-rollout.sh" "$under/ops/infra-activation-scan.sh" "$under/ops/alerts-setup.sh" "$sb/ops/"
cp "$under/ops/lib/infra-rollout-lib.sh" "$sb/ops/lib/"
cp "$under/ops/backup/zyn-backup" "$under/ops/backup/zyn-backup@.service" "$under/ops/backup/zyn-backup@.timer" "$sb/ops/backup/"
cp "$under/ops/custodian/install.sh" "$under/ops/custodian/custodian.env.example" "$sb/ops/custodian/"
# zyn-restore itself is tested by the operators stream; here a stand-in that records its call.
cat > "$sb/ops/backup/zyn-restore" <<'EOF'
#!/usr/bin/env bash
printf 'zyn-restore\t%s\n' "$*" >> "$FAKE_DIR/restore.log"
st=""; while [ $# -gt 0 ]; do [ "$1" = --stage ] && st=$2; shift; done
[ -n "${RESTORE_FAILS:-}" ] && exit 1
mkdir -p "$st/data" && : > "$st/data/notes-212-orchard.tree"
EOF
# alerts-setup.sh is tested by the alerts stream; here a stand-in that records
# its calls and puts the test alert's code where "the phone" can read it.
cat > "$sb/ops/alerts-setup.sh" <<'EOF'
#!/usr/bin/env bash
printf 'alerts-setup\t%s\n' "$*" >> "$FAKE_DIR/alerts.log"
case $1 in
  test) [ -n "${ALERTS_LOST:-}" ] || printf '%s\n' "${3:-}" > "$FAKE_DIR/phone" ;;
esac
exit 0
EOF
( cd "$sb" && git init -q && git -c user.email=t@t -c user.name=t add -A && git -c user.email=t@t -c user.name=t commit -qm sandbox )
commit=$(cd "$sb" && git rev-parse --short=12 HEAD)
cp "$here/fake-ssh" "$work/bin/ssh"
# scp: the file lands on the fake host (the Windows profile is WSL's /mnt/c/Users/<user>).
cat > "$work/bin/scp" <<'EOF'
#!/usr/bin/env bash
src=${@: -2:1} dst=${@: -1}
printf 'scp\t%s %s\n' "$src" "$dst" >> "$FAKE_DIR/scp.log"
. "$FAKEHOST/lib.sh"; . "$FAKE_FIXTURE"
t=${dst%%:*} p=${dst#*:}
case $(fx_host_of_target "$t") in
  windows) out=$(hroot wsl)/mnt/c/Users/${t%@*}/$p ;;
  hetzner) out=$(hroot hetzner)$p ;;
  contabo) out=$(hroot contabo)$p ;;
  *) echo "fake scp: no host $t" >&2; exit 1 ;;
esac
mkdir -p "$(dirname "$out")" && cp "$src" "$out"
EOF
# cargo: a fake binary per --bin (fakehost/tools/run does what the real tool would on a host).
cat > "$work/bin/cargo" <<'EOF'
#!/usr/bin/env bash
t="" bins=""
while [ $# -gt 0 ]; do case $1 in --target) t=$2; shift ;; --bin) bins="$bins $2"; shift ;; esac; shift; done
printf 'cargo\t%s\t%s\n' "$t" "$bins" >> "$FAKE_DIR/cargo.log"
d=target/${t:+$t/}release
for b in $bins; do
  mkdir -p "$d"
  printf '#!/usr/bin/env bash\n# fake-zyn %s %s %s\nexec bash "%s" "%s" "$0" "$@"\n' "$b" "${t:-host}" "${BUILD_TAG:-1}" "$FAKEHOST/tools/run" "$b" > "$d/$b"
  chmod +x "$d/$b"
done
EOF
# date: this machine's clock follows the fake hosts' (their sleeps move it on, not wait).
cat > "$work/bin/date" <<'EOF'
#!/usr/bin/env bash
if [ "$*" = +%s ] && [ -n "${FAKE_DIR:-}" ]; then . "$FAKEHOST/lib.sh"; fh_now; else exec /bin/date "$@"; fi
EOF
chmod +x "$work/bin/"*
export PATH="$work/bin:$PATH" HOME="$work/home" FAKE_FIXTURE="$here/fixture.sh" FAKEHOST="$here/fakehost" POLL_SECS=0
unset ZYN_SSH ZYN_SCP ZYN_CARGO YES
P=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef

# ---- scenarios
# fresh <name> [<scenario>]: a new log and state dir; with a scenario, a copy
# of its hosts and its state (the paths inside moved to the copy).
fresh() {
  export FAKE_DIR=$work/fake-$1 ZYN_ROLLOUT_STATE=$work/state-$1
  rm -rf "$FAKE_DIR" "$ZYN_ROLLOUT_STATE"; mkdir -p "$FAKE_DIR/world" "$ZYN_ROLLOUT_STATE"; : > "$FAKE_DIR/log"
  if [ -n "${2:-}" ]; then
    [ ! -d "$work/fake-$2/hosts" ] || cp -R "$work/fake-$2/hosts" "$FAKE_DIR/"
    cp "$work/fake-$2/world/offset" "$work/fake-$2/world/pid" "$work/fake-$2/world/index" "$FAKE_DIR/world/" 2>/dev/null
    [ ! -d "$FAKE_DIR/hosts" ] || find "$FAKE_DIR/hosts" -type f -exec perl -pi -e "s#\\Q$work/fake-$2/\\E#$FAKE_DIR/#g" {} +
    cp "$work/state-$2/"* "$ZYN_ROLLOUT_STATE/" 2>/dev/null
  fi
  return 0
}
# save_as <name>: keep this scenario's hosts and state as <name>, to start others from.
save_as() {
  local cur=${FAKE_DIR#"$work"/fake-} f=$FAKE_DIR s=$ZYN_ROLLOUT_STATE
  fresh "$1" "$cur"
  export FAKE_DIR=$f ZYN_ROLLOUT_STATE=$s
}
strip() { sed "s#$FAKE_DIR/hosts/[a-z]*##g"; }
INIT_LEFT=""
run() {
  ( cd "$sb" && bash ops/infra-rollout.sh "$@" ) > "$FAKE_DIR/out.raw" 2>&1; echo $? > "$FAKE_DIR/rc"
  strip < "$FAKE_DIR/out.raw" > "$FAKE_DIR/out"
  # After every run, finished or stopped: no unit's env file keeps the ledger init switch.
  local left
  left=$(grep -l '^ZYN_CUSTODY_LEDGER_INIT=' "$FAKE_DIR"/hosts/*/etc/zyn/*.env 2>/dev/null | strip || true)
  [ -z "$left" ] || INIT_LEFT="$INIT_LEFT [$*: $left]"
}
rc() { cat "$FAKE_DIR/rc"; }
out() { cat "$FAKE_DIR/out"; }
tags() { cut -f2 "$FAKE_DIR/log"; }
calls_with() { grep -F -- "$1" "$FAKE_DIR/log" | strip || true; }
fence() { printf '%s\n' "$(printf 'f0%.0s' $(seq 32))" > "$ZYN_ROLLOUT_STATE/fence-$1.pub"; }
H() { echo "$FAKE_DIR/hosts/$1"; }
envf() { cat "$(H "$1")/etc/zyn/$2.env"; }
journal() { [ ! -f "$(H "$1")/.journal" ] || awk -F'\t' -v u="$2" '$2 == u { print $4 }' "$(H "$1")/.journal"; }
statedrop() { grep -vE "$1" "$ZYN_ROLLOUT_STATE/state.log" > "$ZYN_ROLLOUT_STATE/s.t"; mv "$ZYN_ROLLOUT_STATE/s.t" "$ZYN_ROLLOUT_STATE/state.log"; }
# age <secs> [journal secs]: phases 1, 2 and 2air (and their check windows)
# happened that much earlier; so did every journal line (or <journal secs>).
age() {
  local s=$1 js=${2:-$1} f
  for f in "$FAKE_DIR"/hosts/*/.journal; do
    awk -F'\t' -v s="$js" 'BEGIN { OFS = "\t" } { $1 = $1 - s; print }' "$f" > "$f.t" && mv "$f.t" "$f"
  done
  python3 - "$ZYN_ROLLOUT_STATE/state.log" "$s" <<'PY'
import sys, re, datetime
p, s = sys.argv[1], int(sys.argv[2])
out = []
for l in open(p):
    f = l.rstrip("\n").split(" ")
    if len(f) > 3 and f[2] in ("1", "2", "2air", "check"):
        t = datetime.datetime.strptime(f[0], "%Y-%m-%dT%H:%M:%SZ") - datetime.timedelta(seconds=s)
        f[0] = t.strftime("%Y-%m-%dT%H:%M:%SZ")
        for i, x in enumerate(f):
            m = re.match(r"^node_up=(\d+)$", x)
            if m: f[i] = "node_up=%d" % (int(m.group(1)) - s)
            m = re.match(r"^window=(\d+)-(\d+)$", x)
            if m: f[i] = "window=%d-%d" % (int(m.group(1)) - s, int(m.group(2)) - s)
    out.append(" ".join(f))
open(p, "w").write("\n".join(out) + "\n")
PY
}
jadd() { # <host> <unit> <seconds ago> <message>: a journal line in the past
  printf '%s\t%s\t%s\t%s\n' "$(( $(date +%s) + $(cat "$FAKE_DIR/world/offset" 2>/dev/null || echo 0) - $3 ))" "$2" inv-x "$4" >> "$(H "$1")/.journal"
  sort -n -t "$(printf '\t')" -k1,1 "$(H "$1")/.journal" > "$(H "$1")/.journal.t" && mv "$(H "$1")/.journal.t" "$(H "$1")/.journal"
}
RO_TAGS=" probe-unit host-facts host-now seq-health scan-agrees replica-gate mirror-gate custodian-files log-wait anchor-wait custodian-log zcash-facts mirror-file backup-env-check env-has "
# The tags of scripts that reached a host and are not read-only (bash 3.2
# cannot parse a case inside $( ), hence a function).
mutating_tags() {
  local t
  while read -r t; do
    case "$RO_TAGS" in *" $t "*) ;; *) echo "$t" ;; esac
  done
}
order_of_applies() { grep "$(printf '\t')apply-start$(printf '\t')" "$FAKE_DIR/log" | cut -f4 | sed 's/.*apply-\(zyn[a-z-]*\)-[0-9].*/\1/' | tr '\n' ' '; }

# section <title>: a heading; SECTIONS=<regex> runs only the matching ones
# (with what they start from: each scenario names the one it copies).
SECTION_T=$SECONDS
section() {
  [ -z "${SECTION_NAME:-}" ] || printf '  (%s s)\n' $((SECONDS - SECTION_T))
  SECTION_NAME=$1 SECTION_T=$SECONDS
  echo "== $1"
}
echo "== syntax"
for f in ops/infra-rollout.sh ops/infra-activation-scan.sh ops/lib/infra-rollout-lib.sh ops/custodian/install.sh; do
  expect "bash -n $f" "bash -n '$under/$f'"
done
for f in fake-ssh fixture.sh infra-rollout.test.sh fakehost/lib.sh fakehost/tools/run "$here"/fakehost/bin/*; do
  f=${f#"$here"/}
  expect "bash -n ops/tests/$f" "bash -n '$here/$f'"
done
( cd "$under" && bash -c '. ops/lib/infra-rollout-lib.sh; for v in $(compgen -v R_); do printf "%s\n" "${!v}" | bash -n || { echo "$v does not parse"; exit 1; }; [ -n "$(tag_of "${!v}")" ] || { echo "$v has no tag"; exit 1; }; done' ) \
  && ok "every remote script parses and carries a tag" || no "remote scripts parse"
if command -v shellcheck >/dev/null; then
  expect "shellcheck" "shellcheck -S warning -x '$under/ops/infra-rollout.sh' '$under/ops/infra-activation-scan.sh' '$under/ops/lib/infra-rollout-lib.sh' >/dev/null"
else
  echo "  --   shellcheck is not installed; skipped"
fi

# shellcheck source=/dev/null
. "$under/ops/lib/infra-rollout-lib.sh"
DRY=0
# An older checkout (ROLLOUT_UNDER_TEST) may lack some remote scripts: they are empty, and their tests fail.
for v in R_HOST_NOW R_ANCHOR_WAIT R_CUSTODIAN_LOG R_BLIND_WATCH_ON R_BLIND_WATCH_OFF R_PUT_FILE R_RM_FILE R_DETACH_START R_DETACH_CHECK R_APPLY_POLL; do eval ": \"\${$v:=}\""; done

section "the remote scripts, run for real on a fake host (the review's PoCs)"
kv() { awk -v k="$1=" 'index($0, k) == 1 { print substr($0, length(k) + 1); exit }' <<<"$2"; }
fresh bodies
for h in hetzner contabo wsl; do rsh "$h" "$R_HOST_NOW" >/dev/null; done
o=$(rsh hetzner "$R_SCAN_AGREES" zynscan 8093 30)
hz=$(H hetzner)
expect "R-3 scan-agrees: ZynScan answers agrees:true, the gate passes (P1)" "[ \"\$o\" = 'OK zynscan agrees: true' ]" "$o"
o=$(SCAN_DISAGREES=1 rsh hetzner "$R_SCAN_AGREES" zynscan 8093 30)
expect "scan-agrees: agrees:false fails" "grep -q '^FAIL zynscan does not report agrees' <<<\"\$o\"" "$o"
o=$(rsh hetzner "$R_ZCASH_FACTS" 18232 "$hz/var/lib/zyn/zyn-object-node" 212)
expect "R-3 zcash-facts: Zebra gets a JSON request and the tip comes back (P3)" "grep -qx 'zcash_tip=3600000' <<<\"\$o\" && grep -qx 'bridge_cursor=3599990' <<<\"\$o\" && grep -q '\"jsonrpc\":\"2.0\".*\"getblockchaininfo\"' '$FAKE_DIR/curl.log'" "$o
$(cat "$FAKE_DIR/curl.log" 2>/dev/null)"
o=$(rsh hetzner "$R_ZCASH_FACTS" 18232 "$hz/var/lib/zyn/none" 212)
expect "zcash-facts: no cursor file says absent, never a number" "grep -qx 'bridge_cursor=absent' <<<\"\$o\"" "$o"
mkdir -p "$hz/root/pf"; cp "$hz/usr/local/bin/zynscan" "$hz/root/pf/zynscan-preflight"
o=$(rsh hetzner "$R_SCAN_PREFLIGHT" /root/pf/zynscan-preflight zynscan)
expect "R-3 scan-preflight: the new ZynScan agrees, the gate passes (P2)" "grep -q '^OK the new ZynScan agrees' <<<\"\$o\"" "$o"
pf=$(grep 'zyn-rollout-scan-preflight' "$FAKE_DIR/systemd-run.log" 2>/dev/null | tail -1)
expect "R-14 scan-preflight: the unit's env in systemd's order (its env file over Environment=), then the spare port" \
  "grep -q 'ZYN_CHAIN_ID=212 ' <<<\"\$pf\" && ! grep -q 'ZYN_CHAIN_ID=999' <<<\"\$pf\" && grep -q 'ZYN_SCAN_LISTEN=127.0.0.1:18093 ' <<<\"\$pf\" && ! grep -q 'ZYN_SCAN_LISTEN=127.0.0.1:8093' <<<\"\$pf\"" "$pf"
expect "scan-preflight: the transient ZynScan is stopped afterwards" "[ \"\$(sed -n 's/^active=//p' '$hz/.transient/zyn-rollout-scan-preflight' 2>/dev/null)\" = inactive ]"
o=$(PREFLIGHT_DISAGREES=1 rsh hetzner "$R_SCAN_PREFLIGHT" /root/pf/zynscan-preflight zynscan)
expect "scan-preflight: a new ZynScan that disagrees fails" "grep -q '^FAIL the new ZynScan does not agree' <<<\"\$o\"" "$o"
o=$(PORTS_TAKEN=18093 rsh hetzner "$R_SCAN_PREFLIGHT" /root/pf/zynscan-preflight zynscan)
expect "scan-preflight: a taken spare port refuses before starting anything" "grep -q '^FAIL port 18093 is taken' <<<\"\$o\"" "$o"
o=$(rsh hetzner "$R_LOG_WAIT" zyn-object-node - 600 "anchor for epoch [0-9]+ .*broadcast" -)
expect "log-wait: the node anchors in the fake world" "grep -q '^OK zynzapd: anchor for epoch' <<<\"\$o\"" "$o"
t=$(kv now "$(rsh hetzner "$R_HOST_NOW")")
o=$(NO_ANCHORS=212 rsh hetzner "$R_ANCHOR_WAIT" zyn-object-node "$t" 0 600 -); r=$?
expect "R-1 anchor-wait: an anchor from before the action does not count (P4)" "[ $r = 3 ] && grep -q '^NONE' <<<\"\$o\"" "rc=$r $o"
o=$(NO_ANCHORS=212 rsh hetzner "$R_LOG_WAIT" zyn-object-node "$t" 60 "anchor for epoch [0-9]+ .*broadcast" -); r=$?
expect "R-1 log-wait: a line from before the action does not count" "[ $r != 0 ]" "$o"
o=$(rsh hetzner "$R_ANCHOR_WAIT" zyn-object-node "$t" 0 600 -); r=$?
expect "anchor-wait: the next anchor after the action counts" "[ $r = 0 ] && grep -q '^OK epoch=[0-9]' <<<\"\$o\"" "rc=$r $o"
args=(zyn-custodian "$t" "$t" - 'zyn-custodian: (spend policy |no spend policy)' 'zyn-custodian: signed' 'would refuse' 'zyn-custodian: refused' 'signing a blind request')
cp "$hz/.journal" "$hz/.journal.keep"; : > "$hz/.journal"
o=$(rsh hetzner "$R_CUSTODIAN_LOG" "${args[@]}")
expect "R-7 custodian-log: an empty (rotated, volatile) journal shows no start line, for the caller to call unknown (P6)" "grep -qx 'journal=ok' <<<\"\$o\" && grep -qx 'starts=0' <<<\"\$o\"" "$o"
cp "$hz/.journal.keep" "$hz/.journal"
o=$(JOURNAL_BROKEN=hetzner rsh hetzner "$R_CUSTODIAN_LOG" "${args[@]}")
expect "R-7 custodian-log: a journal that cannot be read says so" "grep -qx 'journal=error' <<<\"\$o\"" "$o"
# R-2: an apply whose env holds values with commas (ZYN_CUSTODIANS) runs with exactly them.
ef=$hz/etc/zyn/zyn-mirror.env
rsh hetzner "$R_ENV_STAGE" "$ef" S1 "ZYN_X=127.0.0.1:8210@a1,127.0.0.1:8311@b2,127.0.0.1:8411@c3" ZYN_Y=q >/dev/null
o=$(rsh hetzner "$R_APPLY" zyn-mirror S1 - - - "$ef" "$ef.new-S1" - - 30 "ZYN_X=127.0.0.1:8210@a1,127.0.0.1:8311@b2,127.0.0.1:8411@c3
ZYN_Y=q")
expect "R-2 apply: values with commas pass the env check (P7)" "grep -qx 'OK zyn-mirror' <<<\"\$o\" && grep -qx 'ZYN_X=127.0.0.1:8210@a1,127.0.0.1:8311@b2,127.0.0.1:8411@c3' '$ef'" "$o"
rsh hetzner "$R_ENV_STAGE" "$ef" S2 ZYN_Z=1 >/dev/null
o=$(rsh hetzner "$R_APPLY" zyn-mirror S2 - - - "$ef" "$ef.new-S2" - - 30 "ZYN_Z=2")
expect "apply: a process that does not run with the staged env is restored" "grep -q '^FAILED zyn-mirror does not run with ZYN_Z as staged' <<<\"\$o\" && grep -q '^RESTORED' <<<\"\$o\" && ! grep -q '^ZYN_Z=' '$ef'" "$o"
# R-10: a write that fails half way (a full disk) never leaves a broken file behind.
cp "$hz/usr/local/bin/zyn-mirror" "$work/mirror.orig"
mkdir -p "$hz/root/st"; printf '#!/bin/sh\n# fake-zyn zyn-mirror new\n' > "$hz/root/st/zyn-mirror"
o=$(FAIL_INSTALL=zyn-mirror rsh hetzner "$R_APPLY" zyn-mirror S3 "$hz/usr/local/bin/zyn-mirror" /root/st/zyn-mirror "$(shasum -a 256 "$hz/root/st/zyn-mirror" | cut -d' ' -f1)" - - - - 30 -)
expect "R-10 apply: a binary install that fails half way leaves the old binary, restored and running" "grep -q '^FAILED' <<<\"\$o\" && grep -q '^RESTORED' <<<\"\$o\" && cmp -s '$work/mirror.orig' '$hz/usr/local/bin/zyn-mirror'" "$o"
rm -f "$FAKE_DIR/world/install-failed"
cp "$ef" "$work/mirror-env.orig"
rsh hetzner "$R_ENV_STAGE" "$ef" S4 ZYN_W=1 >/dev/null
o=$(FAIL_MV=.new-S4 rsh hetzner "$R_APPLY" zyn-mirror S4 - - - "$ef" "$ef.new-S4" - - 30 ZYN_W=1)
expect "R-10 apply: an env write that fails leaves the old env file, restored and running" "grep -q '^FAILED' <<<\"\$o\" && grep -q '^RESTORED' <<<\"\$o\" && cmp -s '$work/mirror-env.orig' '$ef'" "$o"


section "a dry run changes nothing, on every phase"
for net in testnet mainnet; do
  for ph in 0 1 2 2air 2e 3 3b 4 5 5c; do
    [ "$net" = testnet ] && [ "$ph" = 2air ] && continue
    fresh "dry-$net-$ph"; fence "$net"
    if [ "$ph" = 5 ]; then printf 'format=1\nchain=%s\nverdict=clean\nassumed_epoch_secs=2\n%s_HARDENING_FROM=900000\n%s_EXIT_RULES_FROM=900000\n%s_WITNESS_FROM=18446744073709551615\nprobe_from=0\n' \
      "$([ $net = testnet ] && echo 212 || echo 26460)" "$(echo $net | tr a-z A-Z)" "$(echo $net | tr a-z A-Z)" "$(echo $net | tr a-z A-Z)" > "$ZYN_ROLLOUT_STATE/proposal-$net.txt"; fi
    run "$ph" "$net"
    bad=$(tags | mutating_tags | sort -u | tr '\n' ' ')
    expect "dry run $ph $net: exit 0, only read-only scripts reached a host" "[ \"\$(rc)\" = 0 ] && [ -z '$bad' ] && [ ! -s \"\$FAKE_DIR/scp.log\" ] && [ ! -s \"\$FAKE_DIR/cargo.log\" ]" "rc=$(rc) mutating: $bad
$(out | tail -15)"
    expect "dry run $ph $net: says it is one, and writes no state" "grep -q 'DRY RUN' \"\$FAKE_DIR/out\" && [ ! -f \"\$ZYN_ROLLOUT_STATE/state.log\" ]"
  done
done

section "the dry run of phase 2 shows what each host would get, and the restore order"
fresh dry2; fence testnet; run 2 testnet
o=$(out)
expect "custodians in order, then the coordinator" "grep '\[dry-run\] .*: apply zyn-' <<<\"\$o\" | sed 's/.*apply \(zyn-[a-z-]*\).*/\1/' | tr '\n' ' ' | grep -q '^zyn-custodian zyn-custodian-testnet zyn-custodian zyn-object-node \$'" "$(grep 'apply zyn-' <<<"$o")"
expect "custodian env: CU-2 and the observe policy" "grep -q 'env-stage .*ZYN_CUSTODY_COORDINATORS=.*ZYN_CUSTODY_CHAIN=212 ZYN_CUSTODY_POLICY=observe ZYN_CUSTODY_VAULT_FVK=/var/zyn/zyn-custodian/viewing.hex ZYN_CUSTODY_MAX_TX_ZAT=100000000' <<<\"\$o\"" "$(grep env-stage <<<"$o" | head -3)"
expect "a first start inits the ledger" "grep -q 'ZYN_CUSTODY_LEDGER_INIT=yes' <<<\"\$o\""
expect "the node gets the key, the chain, pinned custodians and spend ops" "grep -q 'env-stage .*ZYN_CUSTODY_CLIENT_KEY=/etc/zyn/custody-client.key ZYN_CUSTODY_CHAIN=212 ZYN_CUSTODIANS=.*ZYN_CUSTODY_SPEND_OPS=on' <<<\"\$o\""
expect "the restore plan runs backwards" "grep 'restore zyn-' <<<\"\$o\" | sed 's/.*restore //' | tr '\n' ' ' | grep -q '^zyn-object-node zyn-custodian zyn-custodian-testnet zyn-custodian \$'" "$(grep 'restore' <<<"$o")"
expect "the unsafe override is never set" "! grep -q 'ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=' <<<\"\$o\""
expect "the testnet signing round is a gate, on lines after the restart" "grep -q 'an anchor past epoch .* signs and is broadcast within .* of the restart' <<<\"\$o\""

section "mainnet refuses what testnet has not passed"
fresh refuse; fence mainnet
run 0 mainnet --execute --yes
expect "mainnet phase 0 runs (read-only checks, backups)" "[ \"\$(rc)\" = 0 ] && grep -q 'mainnet 0 passed' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(out | tail -8)"
: > "$FAKE_DIR/log"
run 1 mainnet --execute --yes
expect "mainnet phase 1 without testnet phase 1: refused, nothing sent but reads" "[ \"\$(rc)\" != 0 ] && grep -q 'testnet has not passed phase 1' \"\$FAKE_DIR/out\" && ! tags | grep -qE 'apply|env-stage|backup|keygen'" "$(out | tail -5)"
run 2 testnet --execute --yes
expect "a phase without its predecessor is refused" "[ \"\$(rc)\" != 0 ] && grep -q 'phase 0 has not passed on testnet' \"\$FAKE_DIR/out\""

section "testnet, phases 0 to 3, executed against the fake hosts"
fresh tn; fence testnet
run 0 testnet --execute --yes
expect "R-3 phase 0 passes (ZynScan agrees), and takes a backup on every host" "[ \"\$(rc)\" = 0 ] && grep -q 'ok    hetzner:zynscan agrees with the node' \"\$FAKE_DIR/out\" && [ \"\$(calls_with backup | cut -f1 | sort -u | wc -l | tr -d ' ')\" = 3 ]" "$(out | tail -12)"
shares_in=$(for f in "$FAKE_DIR"/hosts/*/root/zyn-rollout-backup-*.tgz; do tar tzf "$f"; done 2>/dev/null | grep -E '(^|/)share-[^/]*\.bin$' || true)
expect "R-13 phase 0's backups hold the policy files but never a key share" "[ -z '$shares_in' ] && for f in \"\$FAKE_DIR\"/hosts/hetzner/root/zyn-rollout-backup-*zyn-custodian.tgz; do tar tzf \"\$f\"; done | grep -q 'viewing.hex'" "$shares_in"
expect "R-11 phase 0 proves on each host that a unit started from an ended session runs to its end" "[ \"\$(calls_with detach-start | cut -f1 | sort -u | wc -l | tr -d ' ')\" = 3 ] && [ \"\$(grep -c 'a unit started from an ended session ran to its end' \"\$FAKE_DIR/out\")\" = 3 ]" "$(grep -i 'session' "$FAKE_DIR/out")"
run 1 testnet --execute --yes
expect "phase 1: the mirror before the replica" "[ \"\$(rc)\" = 0 ] && [ \"\$(order_of_applies)\" = 'zyn-mirror zyn-object-replica ' ]" "$(out | tail -8)"
expect "phase 1: the replica gets ZYN_REPLICA_DIR, the fence keys and an attest key made on its host" "calls_with env-stage | grep -q 'ZYN_REPLICA_DIR=/var/lib/zyn/replica-212 ZYN_FENCE_KEYS=f0f0.* ZYN_REPLICA_ATTEST_KEY=/etc/zyn/replica-attest-212-zyn-object-replica.key' && calls_with keygen | grep -q '^root@95.111.240.24.*zyn-standby'"
expect "phase 1: the attestation must reach the mirror, and the replica's key is recorded" "calls_with mirror-file | grep -q 'chain-212/attest/0123' && grep -q 'testnet 1 passed .*replica_keys=0123456789abcdef' \"\$ZYN_ROLLOUT_STATE/state.log\""
expect "R-1 phase 1: the replica gate reads its log from before the restart on" "calls_with replica-gate | grep -q '5400 [0-9]'"
expect "phase 1 (engine): the mirror gets the fence keys, so it writes handoffs" "envf hetzner zyn-mirror | grep -q '^ZYN_FENCE_KEYS=f0f0'"
save_as tn1
: > "$FAKE_DIR/log"; : > "$FAKE_DIR/scp.log"
run 2 testnet --execute --yes
o=$(out)
expect "phase 2 passes" "[ \"\$(rc)\" = 0 ] && grep -q 'testnet 2 passed' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(tail -25 <<<"$o")"
order=$(grep "$(printf '\t')apply-start$(printf '\t')" "$FAKE_DIR/log")
expect "phase 2: hetzner, contabo, wsl, then the node" "[ \"\$(cut -f1 <<<\"\$order\" | tr '\n' ' ')\" = 'root@168.119.53.39 root@95.111.240.24 wsl:tobia@192.168.1.21 root@168.119.53.39 ' ]" "$order"
expect "phase 2: the WSL upload goes to the user's profile and is taken by name" "grep -q 'tobia@192.168.1.21:zyn-rollout-upload.bin' \"\$FAKE_DIR/scp.log\" && calls_with wsl-take | grep -q '^wsl:tobia@192.168.1.21'"
expect "R-11 phase 2: the apply on WSL outlives wsl.exe returning (a transient unit): share 03 runs the new build under the policy" "envf wsl zyn-custodian | grep -qx 'ZYN_CUSTODY_POLICY=observe' && journal wsl zyn-custodian | grep -q 'spend policy observe'"
expect "phase 2: each custodian's share files go to 0600 first" "[ \"\$(calls_with chmod-shares | wc -l | tr -d ' ')\" = 3 ] && [ \"\$(/usr/bin/stat -c %a \"\$(H contabo)/var/zyn/zyn-custodian-testnet/share-1.bin\" 2>/dev/null || /usr/bin/stat -f %Lp \"\$(H contabo)/var/zyn/zyn-custodian-testnet/share-1.bin\")\" = 600 ]"
pin=$(printf 'a1%.0s' $(seq 32)); pin2=$(printf 'b2%.0s' $(seq 32)); pin3=$(printf 'c3%.0s' $(seq 32))
pins="127.0.0.1:8210@$pin,127.0.0.1:8311@$pin2,127.0.0.1:8411@$pin3"
expect "phase 2: every address pinned to the share that answers there" "calls_with env-stage | tr -d '\\\\' | grep -q \"ZYN_CUSTODIANS=$pins\""
expect "R-2 phase 2: the coordinator came back with the three pinned entries (commas and all) and was kept" "envf hetzner zyn-object-node | grep -qx \"ZYN_CUSTODIANS=$pins\" && ! calls_with restore-unit | grep -q ."
expect "phase 2: custodians trust the recorded replica key, all of them, and check the fence" "[ \"\$(calls_with env-stage | grep 'ZYN_CUSTODY_POLICY=observe' | grep -c 'ZYN_CUSTODY_REPLICA_KEYS=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef ZYN_CUSTODY_REPLICA_QUORUM=1 ZYN_FENCE_KEYS=f0f0')\" = 3 ]"
expect "phase 2: the custodian beside the replica reads its attestation file" "calls_with env-stage | grep '^root@95.111.240.24' | grep -q 'ZYN_CUSTODY_ATTESTATIONS=/var/lib/zyn/replica-212/chain-212.exits.att' && ! calls_with env-stage | grep '^root@168.119.53.39' | grep -q ATTESTATIONS"
expect "phase 2: the node trusts the same replica keys" "calls_with env-stage | grep 'ZYN_CUSTODY_CLIENT_KEY' | grep -q 'ZYN_CUSTODY_REPLICA_KEYS=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef ZYN_CUSTODY_REPLICA_QUORUM=1'"
expect "R-13 phase 2: the coordinator key is made for the user the node runs as" "calls_with keygen | grep 'custody-client.key' | grep -q ' zyn '" "$(calls_with keygen)"
expect "phase 2: the round-one check runs as the coordinator, and its window is recorded" "calls_with custody-check | grep -v -- --who | grep -q 'zyn-object-node' && grep -q 'testnet check ran .*window=[0-9]*-[0-9]*' \"\$ZYN_ROLLOUT_STATE/state.log\""
expect "R-1 phase 2: the anchor gate reads the coordinator's log from before its restart on, and an anchor signed" "calls_with anchor-wait | grep -q 'zyn-object-node [0-9]' && grep -q 'testnet 2 passed .*node_up=[0-9]* anchor=[0-9]' \"\$ZYN_ROLLOUT_STATE/state.log\""
expect "phase 2: LEDGER_INIT is unset after the first start" "[ \"\$(calls_with env-edit | grep -c -- '-ZYN_CUSTODY_LEDGER_INIT')\" = 3 ] && [ -f \"\$(H hetzner)/var/zyn/zyn-custodian/outflow.created\" ]"
expect "phase 2: no call ever sets the unsafe override" "! grep -rq 'ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=yes' \"\$FAKE_DIR/calls\" && ! grep -q 'UNSAFE_BLIND_MAINNET=' \"\$FAKE_DIR/log\""
expect "phase 2: the staged binaries are checked by sha256 on the host" "[ \"\$(calls_with sha-check | wc -l)\" -ge 3 ]"
expect "phase 2: the mainnet custodian beside a testnet one keeps its binary (split)" "[ -f \"\$(H hetzner)/etc/systemd/system/zyn-custodian.service.d/zz-zyn-rollout.conf\" ] && grep -q 'old-zyn' \"\$(H hetzner)/usr/local/bin/zyn-custodian\" && ! journal hetzner zyn-custodian-main | grep -q 'spend policy'"
save_as tn2
run 3 testnet --execute --yes
expect "R-3 phase 3: ZynScan replays first and agrees, then the node gets fencing, then ZynScan" "[ \"\$(rc)\" = 0 ] && calls_with env-stage | grep -q 'ZYN_FENCE_KEYS=f0f0.* ZYN_FENCE_LEASE_SECS=120' && grep -q 'OK the new ZynScan agrees' \"\$FAKE_DIR/out\"" "$(out | tail -12)"
expect "phase 3: the node's health is read after its restart" "calls_with seq-health | grep -qE '212 [0-9]+ '"

: > "$FAKE_DIR/log"
chmod 644 "$(H hetzner)/etc/zyn/backup-212.env"
run 3b testnet --execute --yes
chmod 600 "$(H hetzner)/etc/zyn/backup-212.env"
expect "phase 3b refuses without a filled, owner-only backup env on the host" "[ \"\$(rc)\" != 0 ] && grep -q 'backup.env.example' \"\$FAKE_DIR/out\" && ! tags | grep -q install-backup" "$(out | tail -4)"
run 3b testnet --execute --yes
expect "phase 3b without the offline key: installs, takes a backup, but does not pass" "[ \"\$(rc)\" != 0 ] && grep -q 'testnet 3b installed' \"\$ZYN_ROLLOUT_STATE/state.log\" && ! grep -q 'testnet 3b passed' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(out | tail -8)"
echo key > "$work/offline.key"
RESTORE_FAILS=1 run 3b testnet --execute --yes --backup-from scp:me@nas:/b --backup-identity "$work/offline.key" --backup-signer "$P"
expect "phase 3b: a backup that does not open is a failure" "[ \"\$(rc)\" != 0 ] && grep -q 'testnet 3b failed' \"\$ZYN_ROLLOUT_STATE/state.log\""
run 3b testnet --execute --yes --backup-from scp:me@nas:/b --backup-identity "$work/offline.key" --backup-signer "$(printf 'ee%.0s' $(seq 32))"
expect "phase 3b (engine): a backup signer other than the host's is refused, nothing fetched" "[ \"\$(rc)\" != 0 ] && grep -q 'not the --backup-signer you gave' \"\$FAKE_DIR/out\" && ! grep -q 'scp:me@nas:/b/zyn-backup-212-20261108T120000Z.zsl.*ee' \"\$FAKE_DIR/restore.log\""
run 3b testnet --execute --yes --backup-from scp:me@nas:/b --backup-identity "$work/offline.key" --backup-signer "$P"
expect "phase 3b: the backup the host sent opens here with the offline key" "[ \"\$(rc)\" = 0 ] && grep -q -- \"--from scp:me@nas:/b/zyn-backup-212-20261108T120000Z.zsl --signer $P --identity\" \"\$FAKE_DIR/restore.log\" && grep -q 'testnet 3b passed' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(out | tail -5)"
run 4 testnet --execute --yes
expect "alerts: phase 4 sends a test alert with a code, kept only as its sha256, and waits for it" "[ \"\$(rc)\" = 0 ] && grep -q 'testnet 4 passed .*delivered=pending code_sha=' \"\$ZYN_ROLLOUT_STATE/state.log\" && [ -s \"\$FAKE_DIR/phone\" ] && ! grep -qF \"\$(cat \"\$FAKE_DIR/phone\")\" \"\$ZYN_ROLLOUT_STATE/state.log\" \"\$FAKE_DIR/out\"" "$(out | tail -5)"
run 4 testnet --execute --yes --alert-code 0000000000
expect "alerts: a code other than the one sent is refused" "[ \"\$(rc)\" != 0 ] && grep -q 'not the code the test alert' \"\$FAKE_DIR/out\" && ! grep -q 'testnet 4 passed .*delivered=yes' \"\$ZYN_ROLLOUT_STATE/state.log\""
run 4 testnet --execute --yes --alert-code "$(cat "$FAKE_DIR/phone")"
expect "alerts: the code read on the phone confirms delivery" "[ \"\$(rc)\" = 0 ] && grep -q 'testnet 4 passed .*delivered=yes' \"\$ZYN_ROLLOUT_STATE/state.log\""
save_as tn3

section "the spend policy to enforce (2e), testnet"
fresh enf tn3; age 691200
rm -f "$(H hetzner)/var/zyn/zyn-custodian/outflow.created"
run 2e testnet --execute --yes
expect "2e with no outflow ledger on a custodian: refused, it never makes one afresh" "[ \"\$(rc)\" != 0 ] && grep -q 'no outflow ledger' \"\$FAKE_DIR/out\" && ! calls_with env-stage | grep -q 'LEDGER_INIT=yes' && ! tags | grep -q apply-start" "$(out | tail -6)"
: > "$(H hetzner)/var/zyn/zyn-custodian/outflow.created"
save_as enf0
: > "$FAKE_DIR/log"
run 2e testnet --execute --yes
o=$(out)
expect "R-1 2e passes: enforce on every custodian, the init switch always unset, never set" "[ \"\$(rc)\" = 0 ] && [ \"\$(calls_with env-stage | grep -c 'ZYN_CUSTODY_POLICY=enforce.*-ZYN_CUSTODY_BLIND -ZYN_CUSTODY_LEDGER_INIT')\" = 3 ] && ! calls_with env-stage | grep -q 'LEDGER_INIT=yes' && grep -q 'testnet 2e passed' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(tail -25 <<<"$o")"
expect "R-1 2e: a share the coordinator picks co-signs a real anchor under enforce, after its switch" "grep -q 'ok    hetzner:zyn-custodian co-signed anchor [0-9]* under enforce' <<<\"\$o\" && grep -q 'ok    contabo:zyn-custodian-testnet co-signed anchor' <<<\"\$o\"" "$(grep -E 'ok|--' <<<"$o" | tail -20)"
expect "R-1 2e: the share it never picks for round two is proven by the spend round one of two real anchors" "grep -q 'ok    wsl:zyn-custodian answered the spend round one of anchors [0-9]* [0-9][ 0-9]* under enforce' <<<\"\$o\"" "$(grep wsl <<<"$o")"
seq_tags=$(cut -f2 "$FAKE_DIR/log" | grep -E '^(apply-start|anchor-wait|custodian-log)$' | uniq | tr '\n' ' ')
expect "R-1 2e: each switch is proven (an anchor, then its own log) before the next starts" "grep -q 'apply-start anchor-wait custodian-log .*apply-start anchor-wait custodian-log .*apply-start anchor-wait custodian-log' <<<\"\$seq_tags\"" "$seq_tags"
expect "R-1 2e: before each switch, the other shares answer round one (one at a time, threshold 1)" "[ \"\$(calls_with custody-check | grep -c -- \"--all 127.0.0.1:[0-9]*@[0-9a-f]* 1\")\" -ge 3 ]" "$(calls_with custody-check)"
expect "2e: the custodians run enforce, with blind ops refused" "envf hetzner zyn-custodian | grep -qx 'ZYN_CUSTODY_POLICY=enforce' && ! envf hetzner zyn-custodian | grep -q '^ZYN_CUSTODY_BLIND=' && journal wsl zyn-custodian | grep -q 'spend policy enforce .*blind requests refused'"
expect "R-7 2e: this rollout's own round-one checks did not count as blind signings" "grep -q 'no would-refuse, refusal or blind signing' <<<\"\$o\""
fresh enf-stale enf0
NO_ANCHORS=212 run 2e testnet --execute --yes
expect "R-1 2e: with no anchor after the switch (only older ones in the log) it is unproven: restored (P4, H1)" "[ \"\$(rc)\" != 0 ] && grep -q 'not proven to sign under enforce' \"\$FAKE_DIR/out\" && calls_with restore-unit | grep -q 'zyn-custodian' && grep -q 'testnet 2e restored' \"\$ZYN_ROLLOUT_STATE/state.log\" && envf hetzner zyn-custodian | grep -qx 'ZYN_CUSTODY_POLICY=observe'" "$(out | tail -8)"
fresh enf-refuse enf0
REFUSE_ENFORCE=hetzner:zyn-custodian run 2e testnet --execute --yes
expect "R-1 2e: a share that refuses anchors under enforce fails at once and is put back to observe" "[ \"\$(rc)\" != 0 ] && grep -q 'refused an anchor spend' \"\$FAKE_DIR/out\" && envf hetzner zyn-custodian | grep -qx 'ZYN_CUSTODY_POLICY=observe' && [ \"\$(grep -c \"\$(printf '\t')apply-start\" \"\$FAKE_DIR/log\")\" = 1 ]" "$(out | tail -8)"
fresh enf-start enf0
FAIL_ENFORCE=contabo:zyn-custodian-testnet run 2e testnet --execute --yes
expect "2e: a share that does not start under enforce is put back by its host; the one proven before it stays on enforce" "[ \"\$(rc)\" != 0 ] && ! calls_with restore-unit | grep -q . && envf hetzner zyn-custodian | grep -qx 'ZYN_CUSTODY_POLICY=enforce' && envf contabo zyn-custodian-testnet | grep -qx 'ZYN_CUSTODY_POLICY=observe'" "$(out | tail -8)"
fresh enf-two enf0
perl -pi -e 's/^active=.*/active=no/; s/^pid=.*/pid=0/' "$(H wsl)/.state/zyn-custodian"
run 2e testnet --execute --yes
expect "R-1 2e: with one other share down, it switches nothing (never fewer than two signing)" "[ \"\$(rc)\" != 0 ] && grep -q 'only 1 of the other shares answer' \"\$FAKE_DIR/out\" && ! tags | grep -q apply-start && grep -q 'testnet 2e stopped' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(out | tail -8)"
fresh enf-rot enf0
: > "$(H wsl)/.journal"
run 2e testnet --execute --yes
expect "R-7 2e: a custodian whose journal holds nothing from the week (volatile, rotated): unknown, refused" "[ \"\$(rc)\" != 0 ] && grep -q 'wsl:zyn-custodian: unknown: no start line' \"\$FAKE_DIR/out\" && ! tags | grep -q apply-start" "$(out | tail -8)"
fresh enf-young enf0
for f in "$FAKE_DIR"/hosts/*/.journal; do awk -F'\t' -v s=$((691200 - 172800)) 'BEGIN { OFS = "\t" } { $1 = $1 + s; print }' "$f" > "$f.t" && mv "$f.t" "$f"; done
run 2e testnet --execute --yes
expect "R-7 2e: a journal that reaches back 2 days of the 7 (restarted with a volatile journal): unknown, refused" "[ \"\$(rc)\" != 0 ] && grep -q 'unknown: its journal shows 2 day(s) under observe' \"\$FAKE_DIR/out\" && ! tags | grep -q apply-start" "$(out | tail -8)"
fresh enf-broken enf0
JOURNAL_BROKEN=contabo run 2e testnet --execute --yes
expect "R-7 2e: a journal that cannot be read: unknown, refused" "[ \"\$(rc)\" != 0 ] && grep -q 'contabo:zyn-custodian-testnet: unknown: its journal cannot be read' \"\$FAKE_DIR/out\" && ! tags | grep -q apply-start" "$(out | tail -6)"
fresh enf-blind enf0
jadd contabo zyn-custodian-testnet 86400 "zyn-custodian: signing a blind request (a bare sighash this custodian cannot read) — set ZYN_CUSTODY_BLIND=refuse once the coordinator sends spend requests"
run 2e testnet --execute --yes
expect "R-7 2e: a blind signing in the week counts as a refusal" "[ \"\$(rc)\" != 0 ] && grep -q 'blind signing(s) outside' \"\$FAKE_DIR/out\" && ! tags | grep -q apply-start" "$(out | tail -6)"
fresh enf-would enf0
jadd hetzner zyn-custodian 86400 "zyn-custodian: observe mode — would refuse at round two, signing anyway: zyn-custodian: refused an exit spend: not attested"
run 2e testnet --execute --yes
expect "2e: a would-refuse line in the week refuses" "[ \"\$(rc)\" != 0 ] && grep -q 'would-refuse line(s)' \"\$FAKE_DIR/out\" && ! tags | grep -q apply-start" "$(out | tail -6)"

section "values a host prints are never trusted as paths, numbers or addresses"
fresh hostile tn3
statedrop ' testnet 3b '
for evil in '../../.ssh/authorized_keys' 'zyn-backup-212-20261108T120000Z.zsl/../../x' 'zyn-backup-26460-20261108T120000Z.zsl' '/etc/passwd'; do
  rm -f "$FAKE_DIR/restore.log"; : > "$FAKE_DIR/log"
  HOSTILE_NAME=$evil run 3b testnet --execute --yes --backup-from scp:me@nas:/b --backup-identity "$work/offline.key" --backup-signer "$P"
  expect "a backup named '$evil' by the host: refused, nothing fetched, the timer off" "[ \"\$(rc)\" != 0 ] && [ ! -s \"\$FAKE_DIR/restore.log\" ] && grep -q 'not zyn-backup' \"\$FAKE_DIR/out\" && tags | grep -q backup-off" "$(out | tail -4)"
done
expect "no hostile name reached the state file" "! grep -q 'ssh\\|passwd\\|\\.\\./' \"\$ZYN_ROLLOUT_STATE/state.log\""
HOSTILE_NUM='a[$(touch "$work/pwned")]' run 0 testnet
expect "a clock printed as shell arithmetic is not evaluated" "[ ! -e \"\$work/pwned\" ]"
fresh hostdata; fence testnet
HOSTILE_DATA='/var/lib/x;touch /tmp/p' run 0 testnet
expect "a data directory that is not a plain path is not used" "grep -q 'FAIL  its data directory' \"\$FAKE_DIR/out\""
fresh hostaddr; cp "$work/state-tn1/"* "$ZYN_ROLLOUT_STATE/"
HOSTILE_ADDR='127.0.0.1:8210,$(id):1,127.0.0.1:8411' run 2 testnet --execute --yes
expect "a custodian address that is not host:port stops phase 2 and restores it" "[ \"\$(rc)\" != 0 ] && grep -q 'not host:port' \"\$FAKE_DIR/out\" && tags | grep -q restore-unit" "$(out | tail -5)"

section "a failed gate restores the phase"
for scen in second-custodian coordinator who lost slow; do
  fresh "fail-$scen" tn1
  case $scen in
    second-custodian) FAIL_UNIT=zyn-custodian-testnet run 2 testnet --execute --yes ;;
    coordinator) FAIL_UNIT=zyn-object-node run 2 testnet --execute --yes ;;
    who) WHO_BAD=1 run 2 testnet --execute --yes ;;
    lost) APPLY_LOST=zyn-custodian-testnet run 2 testnet --execute --yes ;;
    slow) SLOW_POLLS=120 run 2 testnet --execute --yes ;;
  esac
  restored=$(calls_with restore-unit | awk -F'\t' '{print $1" "$3}' | sed "s/ '\{0,1\}\(zyn-[a-z-]*\).*/ \1/")
  case $scen in
    second-custodian) want="root@168.119.53.39 zyn-custodian" ;;
    lost) want="root@95.111.240.24 zyn-custodian-testnet
root@168.119.53.39 zyn-custodian" ;;
    *) want="wsl:tobia@192.168.1.21 zyn-custodian
root@95.111.240.24 zyn-custodian-testnet
root@168.119.53.39 zyn-custodian" ;;
  esac
  if [ "$scen" = slow ]; then
    expect "R-11 an apply whose gate takes many polls is waited for (never a count of polls)" "[ \"\$(rc)\" = 0 ] && grep -q 'testnet 2 passed' \"\$ZYN_ROLLOUT_STATE/state.log\"" "rc=$(rc)
$(out | tail -6)"
    continue
  fi
  expect "$scen fails: stops, restores what it changed in reverse, records it" "[ \"\$(rc)\" != 0 ] && [ \"\$restored\" = \"\$want\" ] && grep -q 'testnet 2 restored' \"\$ZYN_ROLLOUT_STATE/state.log\"" "rc=$(rc)
restored:
$restored
$(out | tail -6)"
  [ "$scen" != lost ] || expect "R-11 an apply that ended without a result is restored with the phase" "grep -q 'ended without a result' \"\$FAKE_DIR/out\""
done
expect "after the failed phases the custodians run their old env again" "! grep -q ZYN_CUSTODY_POLICY '$work/fake-fail-who/hosts/hetzner/etc/zyn/zyn-custodian.env' && ! grep -q ZYN_CUSTODY_POLICY '$work/fake-fail-coordinator/hosts/wsl/etc/zyn/zyn-custodian.env'"

section "a custodian that holds a second share (R-9)"
fresh r9; cp "$work/state-tn1/"* "$ZYN_ROLLOUT_STATE/"
SOL_TESTNET=1 run 2 testnet --execute --yes
expect "R-9 a testnet custodian with a Solana share too passes phase 2 and is pinned by its Zcash share" "[ \"\$(rc)\" = 0 ] && journal hetzner zyn-custodian | grep -q 'share zcash a1a1[0-9a-f]*, solana ' && envf hetzner zyn-object-node | grep -q \"127.0.0.1:8210@$pin\"" "$(out | tail -8)"

section "testnet phase 2 with nothing to anchor yet, then 2a (22 Nov 2026)"
fresh noanc tn1
: > "$FAKE_DIR/log"
NO_ANCHORS=212 run 2 testnet --execute --yes
l2=$(grep ' testnet 2 ' "$ZYN_ROLLOUT_STATE/state.log" | tail -1)
expect "testnet phase 2 with no anchor in its window passes, says so, and records the anchor as pending" "[ \"\$(rc)\" = 0 ] && grep -q 'no anchor on testnet within' \"\$FAKE_DIR/out\" && grep -q 'anchor=pending .*a0=[0-9]' <<<\"\$l2\" && ! tags | grep -q restore-unit" "$(out | tail -8)"
expect "testnet phase 2 gives the node a standalone anchor interval when it has none" "envf hetzner zyn-object-node | grep -qx 'ZYN_ANCHOR_IDLE_SECS=21600'"
run 3 testnet
expect "phase 3 on testnet waits for 2a after a phase 2 with no anchor" "grep -q 'has not seen a real anchor yet' \"\$FAKE_DIR/out\"" "$(out | grep -i refuse | head -3)"
NO_ANCHORS=212 run 2a testnet --execute --yes
expect "2a with still nothing anchored stops, changes nothing, records no pass" "[ \"\$(rc)\" != 0 ] && grep -q 'no anchor past epoch' \"\$FAKE_DIR/out\" && ! grep -q ' testnet 2a passed' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(out | tail -4)"
run 2a testnet --execute --yes
pub2=$(tr ' ' '\n' <<<"$l2" | grep '^pub=')
expect "2a passes on a real anchor signed since phase 2, for phase 2's coordinator key" "[ \"\$(rc)\" = 0 ] && grep ' testnet 2a passed ' \"\$ZYN_ROLLOUT_STATE/state.log\" | tr ' ' '\\n' | grep -qx \"\$pub2\"" "$(out | tail -4)"
run 3 testnet
expect "after 2a, phase 3 no longer waits for an anchor" "! grep -q 'has not seen a real anchor yet' \"\$FAKE_DIR/out\""
run 2a mainnet
expect "2a is testnet's only" "[ \"\$(rc)\" != 0 ] && grep -q '2a is testnet' \"\$FAKE_DIR/out\""

section "phase 1 again on hosts it already changed (a new commit, 21 Nov 2026)"
fresh again1 tn1
statedrop ' testnet 1 '
# No anchor since (as on testnet 21 Nov): the replica logs no new verified line.
NO_ANCHORS=212 run 1 testnet --execute --yes
expect "phase 1 rerun: nothing restarts, the replica's verified line from its current run counts, and it passes" "[ \"\$(rc)\" = 0 ] && grep -q 'zyn-object-replica already runs this build with this env' \"\$FAKE_DIR/out\" && grep -q 'testnet 1 passed' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(out | tail -8)"

section "custodians whose env is only Environment= lines in the unit (21 Nov 2026)"
fresh inl; cp "$work/state-tn1/"* "$ZYN_ROLLOUT_STATE/"
INLINE_ENV=1 run 2 testnet
expect "the dry run of phase 2 says it would move each custodian's Environment= lines into an env file, and goes on" "[ \"\$(rc)\" = 0 ] && [ \"\$(grep -c 'move the Environment= lines of zyn-custodian' \"\$FAKE_DIR/out\")\" = 3 ] && ! grep -q 'has no EnvironmentFile' \"\$FAKE_DIR/out\"" "$(out | grep -E 'FAIL|Environment' | head -8)"
fresh inl2; cp "$work/state-tn1/"* "$ZYN_ROLLOUT_STATE/"
INLINE_ENV=1 run 2 testnet --execute --yes
expect "phase 2 passes on custodians that had only Environment= lines" "[ \"\$(rc)\" = 0 ] && grep -q 'testnet 2 passed' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(out | tail -10)"
expect "each moved env file holds the share, the listen address and the staged policy, and the drop-in clears the inline lines" "for hu in hetzner:zyn-custodian contabo:zyn-custodian-testnet wsl:zyn-custodian; do h=\${hu%%:*} u=\${hu#*:}; envf \$h \$u | grep -q '^ZYN_CUSTODY_SHARE=' && envf \$h \$u | grep -q '^ZYN_CUSTODY_LISTEN=127.0.0.1:' && envf \$h \$u | grep -qx 'ZYN_CUSTODY_POLICY=observe' && grep -qx 'Environment=' \"\$(H \$h)/etc/systemd/system/\$u.service.d/zyn-rollout-envfile.conf\" || exit 1; done" "$(envf contabo zyn-custodian-testnet 2>&1 | sed 's/=.*//')"
expect "the moved custodians run under the policy and LEDGER_INIT is out of their env files" "journal contabo zyn-custodian-testnet | grep -q 'spend policy observe' && ! envf contabo zyn-custodian-testnet | grep -q LEDGER_INIT"
expect "the mainnet custodian beside one keeps its own env file, untouched by the move" "[ ! -e \"\$(H hetzner)/etc/systemd/system/zyn-custodian-main.service.d/zyn-rollout-envfile.conf\" ] && ! envf hetzner zyn-custodian-main | grep -q POLICY"
fresh inl3; cp "$work/state-tn1/"* "$ZYN_ROLLOUT_STATE/"
INLINE_ENV=1 FAIL_UNIT=zyn-custodian-testnet run 2 testnet --execute --yes
expect "a failed phase 2 after the move restores the custodian to the env it had (from the moved file)" "[ \"\$(rc)\" != 0 ] && ! envf contabo zyn-custodian-testnet | grep -q POLICY && envf contabo zyn-custodian-testnet | grep -q '^ZYN_CUSTODY_SHARE=' && journal contabo zyn-custodian-testnet | tail -1 | grep -q 'serving on 127.0.0.1:8311'" "$(out | tail -6)
$(journal contabo zyn-custodian-testnet | tail -2)"

section "mainnet phase 2 after testnet: the Air by hand, two shares by script"
fresh mn tn3; fence mainnet
sed 's/ testnet / mainnet /' "$work/state-tn3/state.log" | grep ' mainnet [01] ' >> "$ZYN_ROLLOUT_STATE/state.log"
run 2 mainnet --execute --yes --single-replica-mainnet
expect "alerts first: mainnet phase 2 is refused until mainnet's alerts are in and their test alert confirmed" "[ \"\$(rc)\" != 0 ] && grep -q 'alerts first on mainnet' \"\$FAKE_DIR/out\" && ! tags | grep -qE 'apply-start|env-stage'" "$(out | tail -4)"
rm -f "$FAKE_DIR/phone"
ALERTS_LOST=1 run 4 mainnet --execute --yes
expect "alerts first: mainnet phase 4 runs after phase 1, before custody (no 2air needed)" "[ \"\$(rc)\" = 0 ] && grep -q 'mainnet 4 passed .*delivered=pending' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(out | tail -4)"
run 2 mainnet --execute --yes --single-replica-mainnet
expect "alerts first: a test alert that never arrived (no code to confirm) still refuses mainnet phase 2" "[ \"\$(rc)\" != 0 ] && grep -q 'alerts first on mainnet' \"\$FAKE_DIR/out\" && [ ! -e \"\$FAKE_DIR/phone\" ]"
run 4 mainnet --execute --yes
run 4 mainnet --execute --yes --alert-code "$(cat "$FAKE_DIR/phone")"
expect "alerts first: mainnet phase 4 runs after phase 1 (before custody), and its code is confirmed" "[ \"\$(rc)\" = 0 ] && grep -q 'mainnet 4 passed .*delivered=yes' \"\$ZYN_ROLLOUT_STATE/state.log\" && grep -q 'test contabo [0-9a-f]\\{10\\}' \"\$FAKE_DIR/alerts.log\""
: > "$FAKE_DIR/log"
run 2 mainnet --execute --yes
expect "engine: mainnet phase 2 with one replica and no --single-replica-mainnet: refused before anything changes" "[ \"\$(rc)\" != 0 ] && grep -q 'need two replica keys at quorum two' \"\$FAKE_DIR/out\" && ! tags | grep -qE 'apply-start|env-stage'" "$(out | tail -4)"
: > "$FAKE_DIR/log"
run 2 mainnet --execute --yes --single-replica-mainnet
o=$(out)
expect "R-4 mainnet phase 2 passes with the Air still on its old binary (it fails every round; that is not a gate)" "[ \"\$(rc)\" = 0 ] && grep -q 'mainnet 2 passed .*air=pending' \"\$ZYN_ROLLOUT_STATE/state.log\" && journal contabo zyn-object-mainnet | grep -q 'spend round one: 127.0.0.1:8213: unknown op'" "$(tail -14 <<<"$o")"
expect "mainnet phase 2: Hetzner 01, then Windows 03, then the coordinator on Contabo" "[ \"\$(grep \"\$(printf '\t')apply-start\" \"\$FAKE_DIR/log\" | cut -f1 | tr '\n' ' ')\" = 'root@168.119.53.39 wsl:tobia@192.168.1.21 root@95.111.240.24 ' ]"
expect "mainnet phase 2: the Air is pinned to share 2 and its steps are printed" "calls_with env-stage | grep -q '127.0.0.1:8213@2' && grep -q 'The Air (share 02' <<<\"\$o\" && grep -q 'ZYN_CUSTODY_CHAIN=26460' <<<\"\$o\""
expect "mainnet phase 2: the custodians' chain is 26460" "[ \"\$(calls_with env-stage | grep -c 'ZYN_CUSTODY_CHAIN=26460')\" = 3 ]"
expect "mainnet phase 2: only WSL's custodian gets the Zcash view and its replica's attestations" "calls_with env-stage | grep '^wsl:' | grep 'ZYN_CUSTODY_POLICY' | grep -q 'ZYN_CUSTODY_ZEBRA=127.0.0.1:8232 ZYN_CUSTODY_ATTESTATIONS=/var/lib/zyn/replica-26460/chain-26460.exits.att' && ! calls_with env-stage | grep '^root@168' | grep -q ZYN_CUSTODY_ZEBRA"
expect "mainnet phase 2: one replica beside a share is flagged" "grep -q 'Add a replica on another host' <<<\"\$o\""
expect "mainnet phase 2: never the treasury or SOL/BTC override, never a round two from the check" "! grep -qE 'UNSAFE_BLIND_(TREASURY|SOL_BTC)_MAINNET=' \"\$FAKE_DIR/log\" && ! grep -rq 'round2\|OP_ROUND2' \"\$FAKE_DIR/calls\""
expect "engine: the observe week on 26460 runs with ZYN_CUSTODY_UNSAFE_BLIND_MAINNET (and the chosen single-replica override), with an hourly alert per custodian" "for u in zyn-custodian-main; do envf hetzner \$u | grep -qx 'ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=yes-sign-anything-the-coordinator-sends' && envf wsl \$u | grep -qx 'ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA=yes-one-replica-can-invent-exits' && grep -qx active \"\$(H hetzner)/.timers/zyn-blind-watch@\$u\" && grep -qx active \"\$(H wsl)/.timers/zyn-blind-watch@\$u\"; done && grep -q 'WARN: --single-replica-mainnet' \"\$FAKE_DIR/out\""
expect "engine: custodians and node get the same exit signers, and the anchors' own fee allowance" "[ \"\$(calls_with env-stage | grep -c 'ZYN_CUSTODY_EXIT_SIGNERS=all')\" = 3 ] && calls_with env-stage | grep 'ZYN_CUSTODY_POLICY' | grep -q 'ZYN_CUSTODY_MAX_ANCHOR_FEE_DAY_ZAT=5000000'"
expect "engine: the testnet custodians never get the mainnet overrides" "! grep -rq 'UNSAFE' \"\$(H hetzner)/etc/zyn/zyn-custodian.env\" \"\$(H contabo)/etc/zyn/zyn-custodian-testnet.env\""
run 0 mainnet
expect "engine: phase 0 during the observe week takes the override as expected, and says so" "grep -q 'ok    hetzner:zyn-custodian-main: no unsafe override' \"\$FAKE_DIR/out\" && grep -q 'runs with ZYN_CUSTODY_UNSAFE_BLIND_MAINNET (the observe week)' \"\$FAKE_DIR/out\"" "$(grep -i unsafe "$FAKE_DIR/out")"
expect "phase 2 proves the switch is gone on each custodian it set it on (mainnet: two by script)" "[ \"\$(tags | grep -c '^env-has$')\" = 2 ] && [ \"\$(tags | grep -c '^env-edit$')\" = 2 ]"
expect "mainnet phase 2: the testnet custodian beside it was left on its own build" "journal hetzner zyn-custodian | grep -q 'spend policy observe' && journal hetzner zyn-custodian-main | grep -q 'spend policy observe'"
save_as mn2
grep -h ' testnet 2e passed ' "$work/state-enf/state.log" >> "$ZYN_ROLLOUT_STATE/state.log" 2>/dev/null
: > "$FAKE_DIR/log"
run 2e mainnet --execute --yes
expect "R-6 mainnet 2e before the Air is done (no 2air): refused, nothing sent but reads" "[ \"\$(rc)\" != 0 ] && grep -q 'the Air is not done on mainnet' \"\$FAKE_DIR/out\" && ! tags | grep -qE 'apply-start|env-stage'" "$(out | tail -4)"
run 3 mainnet --execute --yes
expect "R-6 mainnet phase 3 before 2air: refused" "[ \"\$(rc)\" != 0 ] && grep -q 'the Air is not done on mainnet' \"\$FAKE_DIR/out\""
run 2air mainnet --execute --yes
expect "2air with the Air still on its old binary: refused, nothing recorded" "[ \"\$(rc)\" != 0 ] && ! grep -q 'mainnet 2air' \"\$ZYN_ROLLOUT_STATE/state.log\""
# The user does the Air by hand: it answers now.
export AIR_STATE=new
NO_ANCHORS=26460 run 2air mainnet --execute --yes
expect "2air with no anchor in its wait: not passed (round one alone proves no signing)" "[ \"\$(rc)\" != 0 ] && grep -q 'no anchor within' \"\$FAKE_DIR/out\" && ! grep -q 'mainnet 2air passed' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(out | tail -4)"
run 2air mainnet --execute --yes
expect "2air: all three answer round one and a real anchor signs: passed, for this coordinator key" "[ \"\$(rc)\" = 0 ] && grep -q \"mainnet 2air passed .*pub=$P anchor=[0-9]\" \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(out | tail -6)"
save_as mn2air
sleep 1
printf '%s mainnet 2 passed commit=%s pub=%s air=pending\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$commit" "$P" >> "$ZYN_ROLLOUT_STATE/state.log"
run 3 mainnet --execute --yes
expect "R-6 a phase 2 after 2air needs the Air again" "[ \"\$(rc)\" != 0 ] && grep -q 'the Air is not done on mainnet' \"\$FAKE_DIR/out\""
fresh mn-enf mn2air; age 691200
run 2e mainnet --execute --yes
expect "engine: mainnet 2e with one replica needs --single-replica-mainnet again" "[ \"\$(rc)\" != 0 ] && grep -q 'need two replica keys at quorum two' \"\$FAKE_DIR/out\" && ! tags | grep -q apply-start"
: > "$FAKE_DIR/log"
run 2e mainnet --execute --yes --single-replica-mainnet
o=$(out)
expect "mainnet 2e: Hetzner 01 then WSL 03 to enforce, each co-signing a real anchor under it; the Air stays by hand" "[ \"\$(rc)\" = 0 ] && grep -q 'ok    hetzner:zyn-custodian-main co-signed anchor' <<<\"\$o\" && grep -q 'ok    wsl:zyn-custodian-main co-signed anchor' <<<\"\$o\" && grep -q 'the Air: set ZYN_CUSTODY_POLICY=enforce there' <<<\"\$o\"" "$(tail -20 <<<"$o")"
expect "mainnet 2e: the Air is asked round one before each switch" "[ \"\$(calls_with custody-check | grep -c '127.0.0.1:8213@2 1')\" = 2 ]" "$(calls_with custody-check)"
expect "engine: at enforce the blind override is gone from the files and the processes, and the alerts are off" "! envf hetzner zyn-custodian-main | grep -q UNSAFE_BLIND && ! envf wsl zyn-custodian-main | grep -q UNSAFE_BLIND && ! tr '\\0' '\\n' < \"\$(H wsl)/proc/\$(sed -n 's/^pid=//p' \"\$(H wsl)/.state/zyn-custodian-main\")/environ\" | grep -q UNSAFE_BLIND && grep -qx inactive \"\$(H wsl)/.timers/zyn-blind-watch@zyn-custodian-main\" && [ \"\$(grep -c 'runs without ZYN_CUSTODY_UNSAFE_BLIND_MAINNET (file and process)' <<<\"\$o\")\" = 2 ]"
fresh mn-fail2 mn2air; age 691200
echo inactive > "$(H wsl)/.timers/zyn-blind-watch@zyn-custodian-main"
FAIL_ENFORCE=wsl:zyn-custodian-main run 2e mainnet --execute --yes --single-replica-mainnet
expect "security: a 2e failure after share 1 is proven leaves share 1 on enforce, and the share back on observe gets its blind alert again" "[ \"\$(rc)\" != 0 ] && envf hetzner zyn-custodian-main | grep -qx 'ZYN_CUSTODY_POLICY=enforce' && ! envf hetzner zyn-custodian-main | grep -q UNSAFE_BLIND && envf wsl zyn-custodian-main | grep -qx 'ZYN_CUSTODY_POLICY=observe' && envf wsl zyn-custodian-main | grep -q '^ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=' && grep -qx active \"\$(H wsl)/.timers/zyn-blind-watch@zyn-custodian-main\" && grep -qx inactive \"\$(H hetzner)/.timers/zyn-blind-watch@zyn-custodian-main\" && calls_with blind-watch-on | grep -q '^wsl:'" "$(out | tail -10)"
fresh mn-oldnode mn2air; age 691200
perl -pi -e 's/ node_sha=[0-9a-f]*//' "$ZYN_ROLLOUT_STATE/state.log"
run 2e mainnet --execute --yes --single-replica-mainnet
expect "engine: 2e refuses while the coordinator runs no build of this rollout (custodians would refuse its exits)" "[ \"\$(rc)\" != 0 ] && grep -q 'no build this rollout installed' \"\$FAKE_DIR/out\" && ! tags | grep -q apply-start" "$(out | tail -4)"
fresh mn-signers mn2air; age 691200
pidf=$(H contabo)/proc/$(sed -n 's/^pid=//p' "$(H contabo)/.state/zyn-object-mainnet")/environ
tr '\0' '\n' < "$pidf" | sed 's/^ZYN_CUSTODY_EXIT_SIGNERS=.*/ZYN_CUSTODY_EXIT_SIGNERS=threshold/' | tr '\n' '\0' > "$pidf.t" && mv "$pidf.t" "$pidf"
run 2e mainnet --execute --yes --single-replica-mainnet
expect "engine: 2e refuses when the node's exit signers differ from the custodians'" "[ \"\$(rc)\" != 0 ] && grep -q 'ZYN_CUSTODY_EXIT_SIGNERS=threshold, the custodians get all' \"\$FAKE_DIR/out\" && ! tags | grep -q apply-start" "$(out | tail -4)"
unset AIR_STATE

section "round 2: what the rollout refuses to start"
fresh sol; cp "$work/state-mn2/"* "$ZYN_ROLLOUT_STATE/"
statedrop ' mainnet 2 '
SOL_SHARE=1 run 2 mainnet --execute --yes --single-replica-mainnet
expect "a mainnet custodian that also holds a SOL share: refused before anything changes" "[ \"\$(rc)\" != 0 ] && grep -q 'also holds a SOL or BTC share' \"\$FAKE_DIR/out\" && ! tags | grep -qE 'apply-start|env-stage|chmod-shares'" "$(out | tail -4)"
SOL_SHARE=1 run 0 mainnet
expect "and phase 0 says so" "grep -q 'FAIL  hetzner:zyn-custodian-main also holds' \"\$FAKE_DIR/out\""
fresh noatt; grep ' testnet 0 ' "$work/state-tn1/state.log" > "$ZYN_ROLLOUT_STATE/state.log"; cp "$work/state-tn1/fence-testnet.pub" "$ZYN_ROLLOUT_STATE/"
NO_ATTEST_MIRRORS=1 run 1 testnet --execute --yes
expect "a replica with nowhere to publish attestations: phase 1 refuses" "[ \"\$(rc)\" != 0 ] && grep -q 'has no ZYN_REPLICA_ATTEST_MIRRORS' \"\$FAKE_DIR/out\" && ! tags | grep -q apply-start" "$(out | tail -4)"
fresh nomat; grep ' testnet 0 ' "$work/state-tn1/state.log" > "$ZYN_ROLLOUT_STATE/state.log"; cp "$work/state-tn1/fence-testnet.pub" "$ZYN_ROLLOUT_STATE/"
NO_MIRROR_ATTEST_TOKEN=1 run 1 testnet --execute --yes
expect "engine: a mirror without its own attestation token: phase 1 refuses" "[ \"\$(rc)\" != 0 ] && grep -q 'has no ZYN_MIRROR_ATTEST_TOKEN' \"\$FAKE_DIR/out\" && ! tags | grep -q apply-start" "$(out | tail -4)"

section "phase 5: every constant against the proposal, the height against the live cursor, the epoch far"
prop() { printf 'format=1\nchain=212\nverdict=%s\nprobe_from=0\nassumed_epoch_secs=2\nTESTNET_HARDENING_FROM=%s\nTESTNET_EXIT_RULES_FROM=%s\nTESTNET_WITNESS_FROM=18446744073709551615\n%s' "$1" "$2" "$2" "${3-TESTNET_OUTPUT_REFS_FROM=3700000
}" > "$ZYN_ROLLOUT_STATE/proposal-testnet.txt"; }
fresh p5 tn3
p5() { : > "$FAKE_DIR/log"; run 5 testnet --execute --yes; }
noapply() { ! tags | grep -q apply-start; }
prop clean 900000; CONSTS_E=800000 CONSTS_H=3700000 p5
expect "a build without the proposal's constants is refused before any change" "[ \"\$(rc)\" != 0 ] && grep -q 'the build has TESTNET_HARDENING_FROM=800000' \"\$FAKE_DIR/out\" && noapply" "$(out | tail -4)"
prop clean 5100; CONSTS_E=5100 CONSTS_H=3700000 p5
expect "an epoch too near is refused" "[ \"\$(rc)\" != 0 ] && grep -q 'under 12 h' \"\$FAKE_DIR/out\" && noapply" "$(out | tail -4)"
prop review 900000; CONSTS_E=900000 CONSTS_H=3700000 p5
expect "a proposal with findings needs --findings-reviewed" "[ \"\$(rc)\" != 0 ] && grep -q 'findings-reviewed' \"\$FAKE_DIR/out\""
prop partial 900000; : > "$FAKE_DIR/log"; CONSTS_E=900000 CONSTS_H=3700000 run 5 testnet --execute --yes --findings-reviewed
expect "consensus: a partial scan is refused, even with --findings-reviewed" "[ \"\$(rc)\" != 0 ] && grep -q 'verdict is partial' \"\$FAKE_DIR/out\" && noapply" "$(out | tail -3)"
prop clean 900000; perl -pi -e 's/^probe_from=0/probe_from=4000/' "$ZYN_ROLLOUT_STATE/proposal-testnet.txt"; CONSTS_E=900000 CONSTS_H=3700000 p5
expect "consensus: a scan that did not probe from genesis is refused" "[ \"\$(rc)\" != 0 ] && grep -q 'probe_from=4000' \"\$FAKE_DIR/out\" && noapply" "$(out | tail -3)"
prop clean 900000; echo 'TESTNET_TYPED_FROM=900000' >> "$ZYN_ROLLOUT_STATE/proposal-testnet.txt"; CONSTS_E=900000 CONSTS_H=3700000 p5
expect "a build without the typed-rendering epoch the proposal names is refused" "[ \"\$(rc)\" != 0 ] && grep -q 'TESTNET_TYPED_FROM' \"\$FAKE_DIR/out\" && noapply"
prop clean 900000 ''; CONSTS_E=900000 CONSTS_H=1 p5
expect "R-5 a proposal without OUTPUT_REFS_FROM and a build that sets it (below the cursor): refused (H3)" "[ \"\$(rc)\" != 0 ] && grep -q 'TESTNET_OUTPUT_REFS_FROM=1, which no proposal names' \"\$FAKE_DIR/out\" && noapply" "$(out | tail -4)"
prop clean 900000 ''; CONSTS_E=900000 CONSTS_T=900000 p5
expect "R-5 a build that sets a constant the proposal does not name (TYPED_FROM): refused" "[ \"\$(rc)\" != 0 ] && grep -q 'TESTNET_TYPED_FROM=900000, which no proposal names' \"\$FAKE_DIR/out\" && noapply" "$(out | tail -4)"
prop clean 900000; CONSTS_E=900000 CONSTS_H=3700000 CONSTS_MAIN_E=900000 p5
expect "R-5 a testnet build that sets mainnet's rules with no mainnet proposal: refused" "[ \"\$(rc)\" != 0 ] && grep -q 'MAINNET_HARDENING_FROM=900000, which no proposal names' \"\$FAKE_DIR/out\" && noapply" "$(out | tail -4)"
prop clean 900000; CONSTS_E=900000 CONSTS_H=3700000 CONSTS_EXTRA=TESTNET_FOO_FROM=1 p5
expect "R-5 a build that reports a constant this script does not know: refused" "[ \"\$(rc)\" != 0 ] && grep -q 'TESTNET_FOO_FROM, a constant this script does not check' \"\$FAKE_DIR/out\" && noapply" "$(out | tail -4)"
echo 3800000 > "$(H hetzner)/var/lib/zyn/zyn-object-node/chain-212.bridge"
prop clean 900000; CONSTS_E=900000 CONSTS_H=3700000 p5
expect "R-5 the live bridge cursor past the height: refused" "[ \"\$(rc)\" != 0 ] && grep -q 'bridge cursor 3800000 is at or past' \"\$FAKE_DIR/out\" && noapply" "$(out | tail -4)"
rm -f "$(H hetzner)/var/lib/zyn/zyn-object-node/chain-212.bridge"
CONSTS_E=900000 CONSTS_H=3700000 p5
expect "R-5 no bridge cursor to read: refused, not assumed fine" "[ \"\$(rc)\" != 0 ] && grep -q 'has no bridge cursor' \"\$FAKE_DIR/out\" && noapply" "$(out | tail -4)"
echo 3599990 > "$(H hetzner)/var/lib/zyn/zyn-object-node/chain-212.bridge"
ZCASH_TIP=none CONSTS_E=900000 CONSTS_H=3700000 p5
expect "R-5 no Zcash tip to read: refused" "[ \"\$(rc)\" != 0 ] && grep -q 'cannot read the Zcash tip' \"\$FAKE_DIR/out\" && noapply" "$(out | tail -4)"
prop clean 900000; echo 'TESTNET_TYPED_FROM=900000' >> "$ZYN_ROLLOUT_STATE/proposal-testnet.txt"
export CONSTS_T=900000
CONSTS_E=900000 CONSTS_H=3700000 BUILD_TAG=5 p5
expect "a matching build installs: replicas, ZynScan, the sequencer last" "[ \"\$(rc)\" = 0 ] && [ \"\$(order_of_applies)\" = 'zyn-object-replica zynscan zyn-object-node ' ] && grep -q \"testnet 5 installed commit=$commit epoch=900000 node_sha=[0-9a-f]* TESTNET_HARDENING_FROM=900000 .*TESTNET_OUTPUT_REFS_FROM=3700000 .*TESTNET_TYPED_FROM=900000\" \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(out | tail -10)
$(order_of_applies)"
hold_calls=$(cut -f2 "$FAKE_DIR/log" | grep -nE '^(put-file|apply-start|rm-file)$' | cut -d: -f2 | tr '\n' ' ')
expect "consensus: the activation hold goes on the sequencer before any follower, and comes off once the new sequencer is up" "[ \"\$hold_calls\" = 'put-file apply-start apply-start apply-start rm-file ' ] && [ ! -e \"\$(H hetzner)/var/lib/zyn/zyn-object-node/activation-proposal-212.txt\" ] && calls_with put-file | grep -q '/var/lib/zyn/zyn-object-node/activation-proposal-212.txt'" "$hold_calls"
expect "R-5 the cursor is read again just before the sequencer" "[ \"\$(calls_with zcash-facts | wc -l | tr -d ' ')\" -ge 2 ] && grep -q 'still above the live tip' \"\$FAKE_DIR/out\""
save_as p5ok
fresh p5hold p5ok; statedrop ' testnet 5 '
FAIL_UNIT=zyn-object-node CONSTS_E=900000 CONSTS_H=3700000 CONSTS_T=900000 BUILD_TAG=6 p5
expect "consensus: a phase 5 that fails takes the activation hold out again with the restore" "[ \"\$(rc)\" != 0 ] && calls_with rm-file | grep -q 'activation-proposal-212.txt' && [ ! -e \"\$(H hetzner)/var/lib/zyn/zyn-object-node/activation-proposal-212.txt\" ] && grep -q 'testnet 5 restored' \"\$ZYN_ROLLOUT_STATE/state.log\"" "$(out | tail -6)"
fresh p5 p5ok
unset CONSTS_T
TIP_EPOCH=5000 run 5c testnet --execute --yes
expect "5c before the epoch: not yet, nothing recorded" "[ \"\$(rc)\" = 3 ] && ! grep -q 'testnet 5c' \"\$ZYN_ROLLOUT_STATE/state.log\""
TIP_EPOCH=900100 run 5c testnet --execute --yes
expect "5c after the epoch: needs an anchor past it" "[ \"\$(rc)\" = 3 ]"
fresh p5m; cp "$work/state-p5/"* "$ZYN_ROLLOUT_STATE/"
grep ' testnet [0-3] passed' "$work/state-p5/state.log" | sed 's/ testnet / mainnet /' >> "$ZYN_ROLLOUT_STATE/state.log"
printf '%s mainnet 2air passed commit=%s pub=%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$commit" "$P" >> "$ZYN_ROLLOUT_STATE/state.log"
printf 'format=1\nchain=26460\nverdict=clean\nassumed_epoch_secs=2\nMAINNET_HARDENING_FROM=900000\nMAINNET_EXIT_RULES_FROM=900000\nMAINNET_WITNESS_FROM=18446744073709551615\n' > "$ZYN_ROLLOUT_STATE/proposal-mainnet.txt"
run 5 mainnet --execute --yes
expect "mainnet phase 5 without testnet 5c: refused" "[ \"\$(rc)\" != 0 ] && grep -q 'testnet has not passed phase 5c with commit' \"\$FAKE_DIR/out\"" "$(out | tail -4)"
printf '%s testnet 5c passed commit=0123456789ab epoch=900000\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" >> "$ZYN_ROLLOUT_STATE/state.log"
run 5 mainnet --execute --yes
expect "R-8 mainnet phase 5 with testnet's 5c of another commit: refused" "[ \"\$(rc)\" != 0 ] && grep -q \"testnet has not passed phase 5c with commit $commit\" \"\$FAKE_DIR/out\"" "$(out | tail -4)"
run 5c mainnet --execute --yes
expect "R-8 mainnet 5c with testnet's 5c of another commit: refused" "[ \"\$(rc)\" != 0 ] && grep -q 'testnet has not passed phase 5c with commit' \"\$FAKE_DIR/out\"" "$(out | tail -4)"
statedrop ' testnet 3 passed'
printf '%s testnet 3 passed commit=0123456789ab\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" >> "$ZYN_ROLLOUT_STATE/state.log"
run 3 mainnet --execute --yes
expect "R-8 every mainnet phase needs testnet's of this very commit" "[ \"\$(rc)\" != 0 ] && grep -q \"testnet has not passed phase 3 with commit $commit\" \"\$FAKE_DIR/out\"" "$(out | tail -4)"

section "the activation scan wrapper"
fresh scan
( cd "$sb" && bash ops/infra-activation-scan.sh testnet ) > "$FAKE_DIR/out" 2>&1; echo $? > "$FAKE_DIR/rc"
expect "the scan's dry run only reads" "[ \"\$(rc)\" = 0 ] && ! tags | grep -qE 'run-scan|mkstage|cat-proposal' && grep -q 'run-scan' \"\$FAKE_DIR/out\"" "$(out | tail -5)"
( cd "$sb" && bash ops/infra-activation-scan.sh testnet --execute ) > "$FAKE_DIR/out" 2>&1; echo $? > "$FAKE_DIR/rc"
expect "the scan runs on the sequencer, checked against its anchor, and the proposal comes back" "[ \"\$(rc)\" = 0 ] && calls_with run-scan | grep -q \"4990:$P\" && grep -q '^TESTNET_HARDENING_FROM=40000' \"\$ZYN_ROLLOUT_STATE/proposal-testnet.txt\"" "$(out | tail -5)"
expect "R-3 the scan is given the Zcash tip, not only the bridge cursor" "calls_with run-scan | grep -q ' 3600000 3599990 '" "$(calls_with run-scan)"
( cd "$sb" && bash ops/infra-activation-scan.sh testnet --lead-hours 2 ) > "$FAKE_DIR/out" 2>&1
expect "a lead under a day is refused" "grep -q 'at least 24' \"\$FAKE_DIR/out\""

section "env-stage, run for real on a scratch file"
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
o=$(bash -c "set -- $(qargs "$ef" S5 ZYN_X=1)"'; '"$R_ENV_STAGE")
expect "env-stage refuses a file that already runs blind (outside the observe week)" "grep -q 'FAIL .*sets ZYN_CUSTODY_UNSAFE_BLIND_MAINNET outside the observe week' <<<\"\$o\""
printf 'ZYN_CUSTODY_UNSAFE_BLIND_TREASURY_MAINNET=yes-sign-anything-the-coordinator-sends\n' > "$work/z.env"
o=$(bash -c "set -- $(qargs "$work/z.env" S5 ZYN_CUSTODY_POLICY=observe)"'; '"$R_ENV_STAGE")
expect "env-stage refuses a file with the treasury override, whatever the change" "grep -q 'FAIL .*sets ZYN_CUSTODY_UNSAFE_BLIND_TREASURY_MAINNET' <<<\"\$o\""
printf 'ZYN_A=1\n' > "$work/y0.env"
o=$(bash -c "set -- $(qargs "$work/y0.env" S7 ZYN_CUSTODY_POLICY=observe ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=yes-sign-anything-the-coordinator-sends)"'; '"$R_ENV_STAGE" 2>&1)
expect "engine env-stage: the blind override goes in only with observe, at its exact value" "grep -q '^SET ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=' <<<\"\$o\"" "$o"
o=$(bash -c "set -- $(qargs "$work/y0.env" S8 ZYN_CUSTODY_POLICY=enforce ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=yes-sign-anything-the-coordinator-sends)"'; '"$R_ENV_STAGE" 2>&1)
expect "engine env-stage: never with enforce" "grep -q 'FAIL refusing to set ZYN_CUSTODY_UNSAFE_BLIND_MAINNET' <<<\"\$o\"" "$o"
o=$(bash -c "set -- $(qargs "$work/y0.env" S9 ZYN_CUSTODY_POLICY=observe ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=yes)"'; '"$R_ENV_STAGE" 2>&1)
expect "engine env-stage: never another value" "grep -q 'FAIL refusing' <<<\"\$o\"" "$o"
printf 'ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=yes-sign-anything-the-coordinator-sends\n' >> "$work/y0.env"
o=$(bash -c "set -- $(qargs "$work/y0.env" S10 ZYN_X=1)"'; '"$R_ENV_STAGE" 2>&1)
expect "engine env-stage: a file holding it is refused, unless the change keeps observe or takes it out" "grep -q 'outside the observe week' <<<\"\$o\"" "$o"
o=$(bash -c "set -- $(qargs "$work/y0.env" S11 ZYN_CUSTODY_POLICY=enforce -ZYN_CUSTODY_UNSAFE_BLIND_MAINNET)"'; '"$R_ENV_STAGE" 2>&1)
expect "engine env-stage: taking it out at enforce works" "grep -q '^UNSET ZYN_CUSTODY_UNSAFE_BLIND_MAINNET' <<<\"\$o\" && ! grep -q UNSAFE '$work/y0.env.new-S11'" "$o"
printf 'ZYN_A=1\n' > "$work/y.env"
for k in ZYN_CUSTODY_UNSAFE_BLIND_TREASURY_MAINNET ZYN_CUSTODY_UNSAFE_BLIND_SOL_BTC_MAINNET; do
  o=$(bash -c "set -- $(qargs "$work/y.env" S6 "$k=yes-sign-anything-the-coordinator-sends")"'; '"$R_ENV_STAGE" 2>&1)
  expect "env-stage refuses $k" "grep -q 'FAIL' <<<\"\$o\""
done

section "the outside custodian's env (ops/custodian, R-12)"
ce() { printf '%s\n' "$@" > "$work/c.env"; bash "$sb/ops/custodian/install.sh" --check-env "$work/c.env" 2>&1; }
good=("ZYN_CUSTODY_SHARE=/var/lib/zyn-custody/share" "ZYN_CUSTODY_COORDINATORS=$P" "ZYN_CUSTODY_CHAIN=26460" "ZYN_CUSTODY_POLICY=observe" \
  "ZYN_CUSTODY_VAULT_FVK=/var/lib/zyn-custody/share/viewing.hex" "ZYN_CUSTODY_REPLICA_KEYS=$P" "ZYN_CUSTODY_REPLICA_QUORUM=1")
o=$(ce "${good[@]}"); r=$?
expect "R-12 a filled mainnet custodian env passes the check" "[ $r = 0 ]" "$o"
o=$(ce "${good[@]}" "ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=yes-sign-anything-the-coordinator-sends"); r=$?
expect "R-12 --start refuses the unsafe override the custodian's error message names" "[ $r != 0 ] && grep -q 'UNSAFE_BLIND' <<<\"\$o\"" "$o"
o=$(ce "ZYN_CUSTODY_SHARE=/s" "ZYN_CUSTODY_COORDINATORS=$P" "ZYN_CUSTODY_CHAIN=26460"); r=$?
expect "R-12 --start refuses a mainnet share with no spend policy" "[ $r != 0 ] && grep -q 'ZYN_CUSTODY_POLICY' <<<\"\$o\"" "$o"
o=$(ce "ZYN_CUSTODY_SHARE=/s" "ZYN_CUSTODY_COORDINATORS=$P" "ZYN_CUSTODY_CHAIN=26460" "ZYN_CUSTODY_POLICY=enforce"); r=$?
expect "R-12 --start refuses a mainnet policy with no viewing key" "[ $r != 0 ] && grep -q 'ZYN_CUSTODY_VAULT_FVK' <<<\"\$o\"" "$o"
o=$(bash "$sb/ops/custodian/install.sh" --check-env "$sb/ops/custodian/custodian.env.example" 2>&1); r=$?
expect "R-12 the example carries the policy lines, as placeholders the check refuses until filled" "[ $r != 0 ] && grep -q placeholders <<<\"\$o\" && grep -q '^ZYN_CUSTODY_POLICY=' '$sb/ops/custodian/custodian.env.example' && grep -q '^ZYN_CUSTODY_VAULT_FVK=' '$sb/ops/custodian/custodian.env.example' && grep -q '^ZYN_CUSTODY_REPLICA_KEYS=' '$sb/ops/custodian/custodian.env.example'" "$o"

expect "no unit keeps ZYN_CUSTODY_LEDGER_INIT after any phase, passed or stopped" "[ -z \"\$INIT_LEFT\" ]" "$INIT_LEFT"

echo
echo "$pass passed, $failn failed"
[ "$failn" = 0 ]
