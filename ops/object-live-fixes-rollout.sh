#!/usr/bin/env bash
# Live-fixes rollout for the object ledger (DECISIONS §191, LF-3..LF-15):
# the sequencer cannot sign for a holder and replicas check every signature;
# anchors are the vault's own sends; mainnet will not publish unsealed; clock
# posts checked by replicas; no faucet on mainnet; reserved tickers; overflow-
# free fee split; one-pass conservation.
#
#   ops/object-live-fixes-rollout.sh testnet   # from the live-fixes worktree
#   ops/object-live-fixes-rollout.sh mainnet   # from the live-fixes-mainnet worktree
#
# Before anything is replaced, the new ZynScan replays the live journal from
# genesis on a spare port and must agree with the running node: the consensus
# changes (an operator envelope around a holder's intent refused, Mint refused
# on mainnet, the fee split) may not move one sealed root (R-20). Then, as for
# the hotfix: the sequencer first, ZynScan and every replica straight after.
#
# Every step asks first (y/N); YES=1 answers yes to all. Each installed binary
# is backed up beside itself as <name>.bak-<date>; rollbacks are printed.
# The installed path is read from the unit's ExecStart, never assumed.
set -euo pipefail

net=${1:?testnet or mainnet}
stamp=$(date +%Y%m%d-%H%M%S)
arm=target/aarch64-unknown-linux-gnu/release
x86=target/x86_64-unknown-linux-gnu/release
ssh_opts=(-o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=4)

hetzner=root@168.119.53.39   # aarch64: testnet sequencer + ZynScan
contabo=root@95.111.240.24   # x86_64: testnet replica; mainnet sequencer + ZynScan

case "$net" in
  testnet)
    seq_host=$hetzner seq_unit=zyn-object-node seq_src=$arm/zyn-object-node
    scan_host=$hetzner scan_unit=zynscan scan_src=$arm/zynscan
    rep_host=$contabo rep_unit=zyn-object-replica rep_src=$x86/zyn-object-replica
    ;;
  mainnet)
    seq_host=$contabo seq_unit=zyn-object-mainnet seq_src=$x86/zyn-object-node
    scan_host=$contabo scan_unit=zynscan-mainnet scan_src=$x86/zynscan
    # No mainnet replica runs (the Windows box's WSL replica is gone, Oct 2026);
    # ZynScan's replay on Contabo is the only check.
    rep_host= rep_unit=none rep_src=
    ;;
  *) echo "testnet or mainnet" >&2; exit 1 ;;
esac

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

anchored() { # the epoch ZynScan says the chain is anchored through, or empty
  rsh "$scan_host" <<'REMOTE' || true
curl -s -m 10 127.0.0.1:8093/api/summary | python3 -c 'import json,sys; v=json.load(sys.stdin).get("anchored_through"); print(v if isinstance(v, int) and v > 0 else "")' 2>/dev/null
REMOTE
}

gate_replica() { # <target>: verified through the anchored epoch, no DISAGREES
  local target=$1
  echo "== waiting for $rep_unit to verify through epoch $target (up to 90 min)"
  rsh "$rep_host" "$rep_unit" "$target" <<'REMOTE'
set -u
unit=$1 target=$2
id=$(systemctl show -p InvocationID --value "$unit")
end=$((SECONDS + 5400))
while [ $SECONDS -lt $end ]; do
  systemctl is-active --quiet "$unit" || { echo "$unit stopped being active" >&2; exit 1; }
  log=$(journalctl "_SYSTEMD_INVOCATION_ID=$id" --no-pager -o cat || true)
  if grep -qF 'DISAGREES' <<<"$log"; then grep -F 'DISAGREES' <<<"$log" | tail -3 >&2; exit 1; fi
  n=$(grep -oE 'verified through epoch [0-9]+' <<<"$log" | tail -1 | grep -oE '[0-9]+$' || true)
  if [ -n "$n" ] && [ "$n" -ge "$target" ]; then echo "$unit verified through epoch $n"; exit 0; fi
  sleep 15
done
echo "timed out: $unit has not verified through epoch $target" >&2; exit 1
REMOTE
}

cd "$(dirname "$0")/.."

step "0/4 $net: the sequencer is sealing (a halted one would mean its books already fail)"
rsh "$seq_host" "$seq_unit" <<'REMOTE'
set -u
systemctl is-active --quiet "$1" || { echo "$1 is not active" >&2; exit 1; }
journalctl -u "$1" --since "-15 min" --no-pager -o cat | grep -E 'sealed epoch' | tail -1 | grep . \
  || { echo "$1 has not sealed in 15 min" >&2; exit 1; }
journalctl -u "$1" --since "-15 min" --no-pager -o cat | grep -iE 'halt|reconcil|conserv' && { echo "$1 logged a books failure" >&2; exit 1; } || true
REMOTE

step "1/4 build ($net)"
if [ "$net" = testnet ]; then
  cargo zigbuild --release --target aarch64-unknown-linux-gnu -p zynzapd --bin zyn-object-node --bin zynscan
  cargo zigbuild --release --target x86_64-unknown-linux-gnu -p zynzapd --bin zyn-object-replica
else
  cargo zigbuild --release --target x86_64-unknown-linux-gnu -p zynzapd --bin zyn-object-node --bin zynscan --bin zyn-object-replica
fi

step "1b/4 preflight: the new ZynScan replays $net's live journal on 127.0.0.1:18093 and must agree with the node"
pre=/root/zynscan-preflight-$stamp
rcp "$scan_host" "$scan_src" "$pre" || { echo "copy to $scan_host failed; nothing was touched" >&2; exit 1; }
rsh "$scan_host" "$scan_unit" "$pre" <<'REMOTE'
set -u
unit=$1 bin=$2
chmod 755 "$bin"
# The unit's own settings (data dir, node, chain), on a spare port. ZynScan
# only reads the journal, as the running one does.
env_args=$(systemctl show -p Environment --value "$unit")
env $env_args ZYN_SCAN_LISTEN=127.0.0.1:18093 "$bin" > "$bin.log" 2>&1 < /dev/null &
pid=$!
trap 'kill $pid 2>/dev/null; rm -f "$bin"' EXIT
end=$((SECONDS + 2400))
while [ $SECONDS -lt $end ]; do
  kill -0 $pid 2>/dev/null || { echo "the new ZynScan exited:" >&2; tail -5 "$bin.log" >&2; exit 1; }
  if curl -s -m 10 127.0.0.1:18093/api/summary | python3 -c 'import json,sys; sys.exit(0 if json.load(sys.stdin).get("agrees") is True else 1)' 2>/dev/null; then
    curl -s -m 10 127.0.0.1:18093/api/summary | python3 -c 'import json,sys; s=json.load(sys.stdin); print("the new ZynScan agrees: replayed", s["sealed_epochs"], "sealed epochs to the node root;", s["refused"], "refused")'
    rm -f "$bin.log"; exit 0
  fi
  sleep 10
done
echo "timed out: the new ZynScan does not agree with the node; nothing was replaced" >&2; tail -5 "$bin.log" >&2; exit 1
REMOTE

step "2/4 sequencer $seq_unit on $seq_host"
install_on "$seq_host" "$seq_unit" "$seq_src"
rsh "$seq_host" "$seq_unit" <<<'sleep 20; journalctl -u "$1" -n 12 --no-pager -o cat'

step "3/4 ZynScan $scan_unit and replica $rep_unit, straight after"
install_on "$scan_host" "$scan_unit" "$scan_src"
[ -z "$rep_host" ] || install_on "$rep_host" "$rep_unit" "$rep_src"

step "4/4 gates: ZynScan agrees, the replica verifies through the last anchor"
gate_scan
target=$(anchored)
if [ -z "$rep_host" ]; then
  echo "== no replica on $net: ZynScan's agreement is the only check"
elif [ -n "$target" ]; then
  gate_replica "$target"
else
  echo "== no anchor yet on $net: the replica has nothing to verify through; checking it stays active"
  rsh "$rep_host" "$rep_unit" <<<'sleep 30; systemctl is-active "$1"; journalctl -u "$1" -n 5 --no-pager -o cat'
fi

print_rollbacks
echo
echo "Rolled out the object-ledger live fixes to $net."
