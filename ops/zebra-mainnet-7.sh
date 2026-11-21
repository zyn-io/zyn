#!/usr/bin/env bash
# Mainnet Zebra 6.4.2 -> 7.0.0 on Contabo, with the one step 7.0.0 makes
# irreversible covered first.
#
# Zebra 7 moves its state from database format v28 to v29 on first start, and
# 6.x cannot open v29: going back without a copy means a full resync (days).
# So this stops Zebra, copies state/v28 (263 GB on 24 Oct; 431 GB free) to
# state/v28.bak-6.4.2, starts 6.4.2 again, then hands over to
# ops/zebra-upgrade.sh. Zebra 6.4.2 stops at block 3,540,768 (~3 Nov); NU7
# activates at 3,543,405.
#
# Mainnet Zebra is down for the copy (tens of minutes). The object node and
# lightd retry while it is gone. The copy runs detached on the host, so a
# dropped ssh does not stop it; run this script again to resume waiting.
#
#   ops/zebra-mainnet-7.sh          # asks before the stop and before the upgrade
#   ops/zebra-mainnet-7.sh --yes    # both answered yes (no terminal needed)
set -euo pipefail
yes=${1:-}
cd "$(dirname "$0")/.."
host=root@95.111.240.24
ssh_opts=(-o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=4)
state=/var/lib/zyn/zebra/state
bak=$state/v28.bak-6.4.2

remote() { ssh "${ssh_opts[@]}" "$host" "$@"; }

ask() {
  if [ "$yes" = --yes ]; then echo "$1 [y/N] y (--yes)"; return 0; fi
  [ -t 0 ] || { echo "!! no terminal to answer \"$1\"; run in a terminal or pass --yes" >&2; return 1; }
  local a; read -r -p "$1 [y/N] " a; [ "$a" = y ]
}

ask "Stop mainnet Zebra and copy state/v28 to $bak?" || exit 1

remote bash -s -- "$state" "$bak" <<'REMOTE'
set -euo pipefail
state=$1 bak=$2
if [ -f "$bak.done" ]; then echo "== backup already complete: $bak"; exit 0; fi
if [ -f "$bak.running" ] && kill -0 "$(cat "$bak.running")" 2>/dev/null; then
  echo "== backup already running (pid $(cat "$bak.running"))"; exit 0
fi
[ -d "$state/v28" ] || { echo "!! no $state/v28 — already on v29? Not touching anything." >&2; exit 1; }
need=$(du -sb "$state/v28" | cut -f1); free=$(df -B1 --output=avail "$state" | tail -1)
[ "$free" -gt $((need + 50*1024*1024*1024)) ] || { echo "!! not enough room for the copy plus 50 GB" >&2; exit 1; }
echo "== stopping zebrad-mainnet (clean flush, up to 180 s)"
docker stop -t 180 zebrad-mainnet >/dev/null
rm -rf "$bak"
setsid nohup bash -c "cp -a '$state/v28' '$bak' && touch '$bak.done'; rm -f '$bak.running'; docker start zebrad-mainnet >/dev/null" \
  >"$bak.log" 2>&1 < /dev/null &
echo $! > "$bak.running"
echo "== copying in the background (pid $!); Zebra restarts on 6.4.2 when it is done"
REMOTE

echo "== waiting for the copy (checks every 60 s; safe to interrupt and run again)"
until remote "test -f '$bak.done'"; do
  if ! remote "test -f '$bak.running'"; then
    echo "!! the copy stopped without finishing; see $bak.log on the host. Zebra was restarted on 6.4.2." >&2
    exit 1
  fi
  printf '   %s copied\n' "$(remote "du -sh '$bak' 2>/dev/null | cut -f1")"
  sleep 60
done
echo "== backup complete: $bak"

echo "== waiting for Zebra 6.4.2 to answer again"
for _ in $(seq 1 60); do
  remote "curl -s -m5 -H 'content-type: application/json' -d '{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"getblockcount\",\"params\":[]}' 127.0.0.1:8232 | grep -q result" && break
  sleep 10
done

ask "Upgrade mainnet Zebra to 7.0.0 now (v28 -> v29, backup kept)?" || { echo "Stopped before the upgrade. Run ops/zebra-upgrade.sh contabo 7.0.0 when ready."; exit 0; }
ops/zebra-upgrade.sh contabo 7.0.0
cat <<EOF

If 7.0.0 misbehaves, the rollback ops/zebra-upgrade.sh prints also needs the
v28 state back first, because 6.4.2 cannot read v29:
  ssh $host 'docker stop -t 180 zebrad-mainnet; rm -rf $state/v29; cp -a $bak $state/v28'
then the printed rollback. Once 7.0.0 has run a day:  ssh $host 'rm -rf $bak $bak.done $bak.log'
EOF
