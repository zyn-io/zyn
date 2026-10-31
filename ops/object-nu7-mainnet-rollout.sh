#!/usr/bin/env bash
# NU7 on mainnet (DECISIONS §193): Zcash mainnet moves to NU7 at block
# 3,543,405 (Zebra 7.0.0, zcash_protocol 0.11.0). A build without that height
# skips NU7 transactions in the deposit scan (deposits uncredited), refuses to
# sign exits and anchors, and lightd stalls at the activation block. This
# installs the build that knows it, on Contabo, before activation:
#
#   cd /Users/tobiasd/Downloads/zyn-nu7-wt && ops/object-nu7-mainnet-rollout.sh
#
# ZynScan replays the live journal with the new build first (nothing in the
# ledger changes; this is a Zcash-side update). ZYN_CONFIRMATIONS for the
# mainnet node goes x3 (12 -> 36), so a deposit waits the same time after NU7
# shortens blocks to 25 s; until activation that is about 45 minutes instead
# of 15. Custodians sign a bare sighash and need nothing (§156.4).
#
# Every step asks first (y/N); YES=1 answers yes to all. Each installed binary
# is backed up beside itself as <name>.bak-<date>; rollbacks are printed.
set -euo pipefail

stamp=$(date +%Y%m%d-%H%M%S)
x86=target/x86_64-unknown-linux-gnu/release
ssh_opts=(-o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=4)
contabo=root@95.111.240.24
nu7_height=3543405

seq_host=$contabo seq_unit=zyn-object-mainnet seq_src=$x86/zyn-object-node
scan_host=$contabo scan_unit=zynscan-mainnet scan_src=$x86/zynscan
ld_host=$contabo ld_unit=zyn-lightd ld_src=$x86/zyn-lightd
seq_env=/etc/zyn/zyn-object-mainnet.env

rollbacks=()
print_rollbacks() {
  [ ${#rollbacks[@]} -gt 0 ] || return 0
  echo "== rollback (each restores the binary this run kept and restarts its unit):"
  printf '   %s\n' "${rollbacks[@]}"
}
trap 'rc=$?; if [ $rc -ne 0 ]; then echo "STOPPED (exit $rc)" >&2; print_rollbacks >&2; fi' EXIT

step() {
  if [ "${YES:-}" = 1 ]; then echo "== $1"; return 0; fi
  local a
  read -r -p "$1 -- go? [y/N] " a
  [ "$a" = y ] || { echo "stopped before: $1" >&2; exit 1; }
}

# rsh <host> <bash args...>: run `bash -s <args>` as root on a host, script on
# stdin. A `wsl:` host is the Windows box's WSL distro, reached through cmd.
rsh() {
  local host=$1; shift
  if [[ $host == wsl:* ]]; then
    ssh "${ssh_opts[@]}" "${host#wsl:}" wsl -d zyn -u root -- bash -s -- "$@"
  else
    ssh "${ssh_opts[@]}" "$host" bash -s -- "$@"
  fi
}

# rcp <host> <local file> <remote path>
rcp() {
  local host=$1 src=$2 dst=$3
  if [[ $host == wsl:* ]]; then
    # The upload lands in the ssh user's own profile, and is taken from
    # there by name: a glob over C:\Users\* picked whichever sorted first,
    # and C:\Users\Public (writable by every Windows user) sorts first.
    # The install below also checks the bytes against the local build.
    local win=${host#wsl:}
    win=${win%@*}
    scp "${ssh_opts[@]}" "$src" "${host#wsl:}:zyn-hotfix-upload.bin"
    rsh "$host" "$dst" "$win" <<'REMOTE'
set -e
src="/mnt/c/Users/$2/zyn-hotfix-upload.bin"
[ -f "$src" ] || { echo "no upload at $src" >&2; exit 1; }
install -m755 "$src" "$1" && rm -f "$src"
REMOTE
  else
    scp "${ssh_opts[@]}" "$src" "$host:$dst"
  fi
}

unit_bin() { # <host> <unit>: the binary the unit runs
  rsh "$1" "$2" <<'REMOTE'
systemctl show -p ExecStart --value "$1" | grep -oE 'path=[^ ;]+' | head -1 | cut -d= -f2
REMOTE
}

install_script() {
  cat <<'REMOTE'
unit=$1 bin=$2 stamp=$3 want=$4
bak=$bin.bak-$stamp
new=$bin.new
refuse() { echo "$*"; rm -f "$new"; exit 1; }
es=$(systemctl show -p ExecStart --value "$unit") || refuse "cannot read $unit"
grep -qF "path=$bin " <<<"$es" || refuse "$unit does not run $bin; not touching it"
[ ! -e "$bak" ] || refuse "$bak already exists; not overwriting it"
[ -s "$new" ] || refuse "$new is missing or empty"
# The bytes about to run as $unit are the ones built here, not whatever
# reached $new on the way.
[ "$(sha256sum "$new" | cut -d' ' -f1)" = "$want" ] || refuse "$new is not the binary that was sent (sha256 differs); not installing it"
systemctl stop "$unit" || refuse "systemctl stop $unit failed; nothing was changed"
made_bak=0 ok=0
if cp -p "$bin" "$bak"; then
  made_bak=1
  echo "BACKUP $bak"
  if install -m755 "$new" "$bin" && systemctl start "$unit" && sleep 8 && systemctl is-active --quiet "$unit"; then
    ok=1
  fi
fi
rm -f "$new"
if [ $ok = 1 ]; then echo "$unit active; previous binary kept as $bak"; exit 0; fi
echo "FAILED installing $bin or starting $unit; restoring the previous binary"
journalctl -u "$unit" -n 20 --no-pager || true
systemctl stop "$unit" || true
[ $made_bak = 1 ] && { install -m755 "$bak" "$bin" || echo "RESTORE of $bin FROM $bak FAILED"; }
systemctl start "$unit" || echo "systemctl start $unit FAILED"
sleep 3
systemctl is-active --quiet "$unit" && echo "$unit is running again" || echo "$unit is NOT active even after restoring: journalctl -u $unit"
exit 1
REMOTE
}

# install_on <host> <unit> <local binary>
install_on() {
  local host=$1 unit=$2 src=$3 bin want have script rc i out
  bin=$(unit_bin "$host" "$unit")
  [ -n "$bin" ] || { echo "cannot read the binary $unit runs on $host" >&2; return 1; }
  want=$(shasum -a 256 "$src" | cut -d' ' -f1)
  have=$(rsh "$host" "$bin" "$unit" <<'REMOTE' || true
sha256sum "$1" 2>/dev/null | cut -d' ' -f1; systemctl is-active --quiet "$2" && echo active
REMOTE
)
  if [ "$(head -1 <<<"$have")" = "$want" ] && grep -qx active <<<"$have"; then
    echo "== $unit on $host already runs this build; left as it is"; return 0
  fi
  echo "!! do not interrupt while $unit is replaced on $host (the host finishes or restores by itself)"
  rcp "$host" "$src" "$bin.new" || { echo "copy to $host failed; nothing was touched" >&2; return 1; }
  script=/root/.zyn-hotfix-install-$unit-$stamp.sh
  { echo "cat > $script <<'INNER'"; install_script; echo "INNER"; echo "setsid nohup bash -c 'bash \"\$0\" \"\$@\"; echo \$? > \"\$0.rc\"' $script $unit $bin $stamp $want > $script.log 2>&1 < /dev/null &"; } | rsh "$host" \
    || { echo "could not start the install on $host" >&2; return 1; }
  rc=
  for i in $(seq 1 90); do
    sleep 5
    rc=$(rsh "$host" "$script" <<<'cat "$1.rc" 2>/dev/null' || true)
    [ -z "$rc" ] || break
  done
  out=$(rsh "$host" "$script" <<<'cat "$1.log"' || true)
  printf '%s\n' "$out" | sed 's/^/   [remote] /'
  if grep -q '^BACKUP ' <<<"$out"; then
    rollbacks+=("$host: install -m755 $bin.bak-$stamp $bin && systemctl restart $unit")
  fi
  [ -n "$rc" ] || { echo "no result from $host after 7.5 min" >&2; return 1; }
  rsh "$host" "$script" <<<'rm -f "$1" "$1.rc" "$1.log"' || true
  [ "$rc" = 0 ] || { echo "install on $host failed (exit $rc)" >&2; return 1; }
}

gate_scan() { # ZynScan replays to the node's root: "agrees": true
  echo "== waiting for $scan_unit agrees:true (up to 20 min)"
  rsh "$scan_host" "$scan_unit" <<'REMOTE'
set -u
end=$((SECONDS + 1200))
while [ $SECONDS -lt $end ]; do
  systemctl is-active --quiet "$1" || { echo "$1 stopped being active" >&2; exit 1; }
  if curl -s -m 10 127.0.0.1:8093/api/summary | python3 -c 'import json,sys; sys.exit(0 if json.load(sys.stdin).get("agrees") is True else 1)' 2>/dev/null; then
    echo "$1 agrees: true"; exit 0
  fi
  sleep 10
done
echo "timed out: $1 does not report agrees: true" >&2; exit 1
REMOTE
}

cd "$(dirname "$0")/.."

step "0/5 mainnet: Zebra knows NU7 at $nu7_height and is below it; the sequencer is sealing"
rsh "$seq_host" "$seq_unit" "$nu7_height" <<'REMOTE'
set -u
unit=$1 h=$2
info=$(curl -s -m 15 -H content-type:application/json -d '{"jsonrpc":"2.0","id":1,"method":"getblockchaininfo","params":[]}' 127.0.0.1:8232) \
  || { echo "mainnet Zebra on 127.0.0.1:8232 did not answer" >&2; exit 1; }
python3 - "$h" "$info" <<'PY'
import json, sys
h = int(sys.argv[1]); r = json.loads(sys.argv[2])["result"]
nu7 = r.get("upgrades", {}).get("77190ad9")
if not nu7 or nu7.get("activationheight") != h:
    sys.exit(f"Zebra does not have NU7 at {h}: {nu7}")
if r["blocks"] >= h:
    sys.exit(f"tip {r['blocks']} is past NU7 ({h}): lower the node's bridge cursor to {h - 1} first, so skipped deposits are scanned again (RUNBOOK NU7)")
print(f"Zebra: tip {r['blocks']}, NU7 at {h}, {h - r['blocks']} blocks to go")
PY
systemctl is-active --quiet "$unit" || { echo "$unit is not active" >&2; exit 1; }
journalctl -u "$unit" --since "-15 min" --no-pager -o cat | grep -E 'sealed epoch' | tail -1 | grep . \
  || { echo "$unit has not sealed in 15 min" >&2; exit 1; }
REMOTE

step "1/5 build (x86_64: node, ZynScan, lightd)"
cargo zigbuild --release --target x86_64-unknown-linux-gnu -p zynzapd --bin zyn-object-node --bin zynscan --bin zyn-lightd

step "1b/5 preflight: the new ZynScan replays mainnet's journal on 127.0.0.1:18093 and must agree with the node"
pre=/root/zynscan-preflight-$stamp
rcp "$scan_host" "$scan_src" "$pre" || { echo "copy to $scan_host failed; nothing was touched" >&2; exit 1; }
rsh "$scan_host" "$scan_unit" "$pre" <<'REMOTE'
set -u
unit=$1 bin=$2
chmod 755 "$bin"
env_args=$(systemctl show -p Environment --value "$unit")
env $env_args ZYN_SCAN_LISTEN=127.0.0.1:18093 "$bin" > "$bin.log" 2>&1 < /dev/null &
pid=$!
trap 'kill $pid 2>/dev/null; rm -f "$bin"' EXIT
end=$((SECONDS + 2400))
while [ $SECONDS -lt $end ]; do
  kill -0 $pid 2>/dev/null || { echo "the new ZynScan exited:" >&2; tail -5 "$bin.log" >&2; exit 1; }
  if curl -s -m 10 127.0.0.1:18093/api/summary | python3 -c 'import json,sys; sys.exit(0 if json.load(sys.stdin).get("agrees") is True else 1)' 2>/dev/null; then
    echo "the new ZynScan agrees with the node"; rm -f "$bin.log"; exit 0
  fi
  sleep 10
done
echo "timed out: the new ZynScan does not agree with the node; nothing was replaced" >&2; tail -5 "$bin.log" >&2; exit 1
REMOTE

step "2/5 sequencer $seq_unit: ZYN_CONFIRMATIONS x3 in $seq_env, then the NU7 build"
rsh "$seq_host" "$seq_env" "$stamp" <<'REMOTE'
set -u
env=$1 stamp=$2
cur=$(grep -E '^ZYN_CONFIRMATIONS=[0-9]+$' "$env" | cut -d= -f2)
[ -n "$cur" ] || { echo "no ZYN_CONFIRMATIONS in $env" >&2; exit 1; }
if [ "$cur" -ge 36 ]; then echo "ZYN_CONFIRMATIONS is $cur already"; exit 0; fi
cp -p "$env" "$env.bak-$stamp"
sed -i -E "s/^ZYN_CONFIRMATIONS=$cur\$/ZYN_CONFIRMATIONS=$((cur * 3))/" "$env"
echo "ZYN_CONFIRMATIONS $cur -> $(grep -E '^ZYN_CONFIRMATIONS=' "$env" | cut -d= -f2) (previous file kept as $env.bak-$stamp)"
REMOTE
rollbacks+=("$seq_host: cp -p $seq_env.bak-$stamp $seq_env  (ZYN_CONFIRMATIONS; restart $seq_unit after)")
install_on "$seq_host" "$seq_unit" "$seq_src"
# install_on leaves a unit alone when it already runs this build (a re-run),
# so the env change could sit unapplied: restart if the process predates the
# file, then read the value the running process has.
rsh "$seq_host" "$seq_unit" "$seq_env" <<'REMOTE'
set -u
unit=$1 env=$2
want=$(grep -E '^ZYN_CONFIRMATIONS=' "$env" | cut -d= -f2)
started=$(date -d "$(systemctl show -p ActiveEnterTimestamp --value "$unit")" +%s)
if [ "$started" -lt "$(stat -c %Y "$env")" ]; then
  echo "$unit started before $env changed; restarting it"
  systemctl restart "$unit" && sleep 8
fi
systemctl is-active --quiet "$unit" || { echo "$unit is not active" >&2; exit 1; }
pid=$(systemctl show -p MainPID --value "$unit")
have=$(tr '\0' '\n' < "/proc/$pid/environ" | grep -E '^ZYN_CONFIRMATIONS=' | cut -d= -f2)
[ "$have" = "$want" ] || { echo "$unit runs with ZYN_CONFIRMATIONS=$have, the file says $want" >&2; exit 1; }
echo "$unit runs with ZYN_CONFIRMATIONS=$have"
REMOTE
rsh "$seq_host" "$seq_unit" <<<'sleep 20; journalctl -u "$1" -n 12 --no-pager -o cat'

step "3/5 ZynScan $scan_unit and lightd $ld_unit"
install_on "$scan_host" "$scan_unit" "$scan_src"
install_on "$ld_host" "$ld_unit" "$ld_src"

step "4/5 gates: ZynScan agrees; the node seals and its deposit bridge is on; lightd is serving"
gate_scan
rsh "$seq_host" "$seq_unit" "$ld_unit" <<'REMOTE'
set -u
id=$(systemctl show -p InvocationID --value "$1")
end=$((SECONDS + 300))
while [ $SECONDS -lt $end ]; do
  log=$(journalctl "_SYSTEMD_INVOCATION_ID=$id" --no-pager -o cat || true)
  if grep -q 'deposit bridge ON' <<<"$log" && grep -q 'sealed epoch' <<<"$log"; then
    echo "$1: deposit bridge on and sealing"; break
  fi
  sleep 10
done
[ $SECONDS -lt $end ] || { echo "$1 has not logged 'deposit bridge ON' and a sealed epoch in 5 min" >&2; exit 1; }
systemctl is-active --quiet "$2" || { echo "$2 is not active" >&2; exit 1; }
journalctl -u "$2" -n 5 --no-pager -o cat
REMOTE

step "5/5 Nap (not this script): deploy nap-web and publish Nap for Chrome 0.4.7, from the zyn-nu7-nap-wt worktree"
echo "   cd /Users/tobiasd/Downloads/zyn-nu7-nap-wt/apps/nap-web && /opt/homebrew/bin/wrangler pages deploy dist --project-name nap-web --branch main"
echo "   Nap for Chrome: apps/extension/release/nap-wallet-0.4.7-chrome.zip in the same worktree"

print_rollbacks
echo
echo "Mainnet runs the NU7 build. After block $nu7_height: check the next deposit is credited and the next exit signs."
