#!/usr/bin/env bash
# NU8 on mainnet (Contabo): the running build (halt-hotfix 91afa1e) plus the
# NU8 commits on branch nu8-hotfix — v7 transactions read (txread.rs), v5/v6
# under NU8's branch id read, anything unreadable stops the walk instead of
# being skipped, NU8 signing, and zyn-lightd serving blocks past 3,685,000.
#
# Since NU8 (17 Dec, 3,685,000) the running node has skipped every NU8
# transaction, so its saved note trees are off. On start the node sees that
# (root check against Zebra) and re-seeds both trees from ZYN_FROM_HEIGHT
# (3,479,600), walking ~206k blocks. Lossless — the vault's one Ironwood note
# is found again — but ZEC deposits and anchors wait until the walk reaches
# the tip. ETH/SOL bridges and the ledger itself keep running.
#
# What it does: checks both files' sha256 here and on the host; keeps the
# running binaries as *.bak-<stamp> and the old note trees in
# /var/lib/zyn/object-mainnet/pre-nu8-<stamp>/; installs; restarts
# zyn-lightd, then zyn-object-mainnet; waits for "vault address (mainnet)" and
# "deposit bridge ON"; on failure puts both old binaries back.
#
#   ops/object-nu8-mainnet.sh ~/.zyn/nu8/zyn-object-node.mainnet-nu8 ~/.zyn/nu8/zyn-lightd.mainnet-nu8
set -euo pipefail
node_src=${1:?path to the x86_64 zyn-object-node built from nu8-hotfix}
lightd_src=${2:?path to the x86_64 zyn-lightd built from nu8-hotfix}
want_node=070741703f458dad41a51598a3ff2d54f4a8ced389d7d8e1c3f3134a3b9de3a6
want_lightd=dc1b176d3558268b47d35988ea640eff2eaa7d0fdf747b7bfbbdde285b424439
host=root@95.111.240.24
for pair in "$node_src $want_node" "$lightd_src $want_lightd"; do
  set -- $pair
  have=$(shasum -a 256 "$1" | cut -d' ' -f1)
  [ "$have" = "$2" ] || { echo "!! $1 is not the reviewed build (sha256 $have)" >&2; exit 1; }
done

scp -q "$node_src" "$host:/root/zyn-object-node.nu8"
scp -q "$lightd_src" "$host:/root/zyn-lightd.nu8"
ssh -o BatchMode=yes "$host" bash -s -- "$want_node" "$want_lightd" <<'REMOTE'
set -euo pipefail
want_node=$1 want_lightd=$2
node=/usr/local/bin/zyn-object-node lightd=/usr/local/bin/zyn-lightd unit=zyn-object-mainnet
state=/var/lib/zyn/object-mainnet
stamp=$(date -u +%Y%m%d-%H%M%S)
[ "$(sha256sum /root/zyn-object-node.nu8 | cut -d' ' -f1)" = "$want_node" ] || { echo "!! the sent node differs; nothing installed" >&2; exit 1; }
[ "$(sha256sum /root/zyn-lightd.nu8 | cut -d' ' -f1)" = "$want_lightd" ] || { echo "!! the sent lightd differs; nothing installed" >&2; exit 1; }
systemctl show -p ExecStart --value "$unit" | grep -qF "path=$node " || { echo "!! $unit does not run $node" >&2; exit 1; }
systemctl show -p ExecStart --value zyn-lightd | grep -qF "path=$lightd " || { echo "!! zyn-lightd does not run $lightd" >&2; exit 1; }

cp -p "$node" "$node.bak-$stamp"
cp -p "$lightd" "$lightd.bak-$stamp"
mkdir -p "$state/pre-nu8-$stamp"
cp -p "$state"/notes-26460-*.tree "$state/pre-nu8-$stamp/"

install -m755 /root/zyn-lightd.nu8 "$lightd"
systemctl restart zyn-lightd
since=$(date '+%Y-%m-%d %H:%M:%S')
install -m755 /root/zyn-object-node.nu8 "$node"
systemctl restart "$unit"
ok=0
for _ in $(seq 1 36); do
  sleep 5
  log=$(journalctl -u "$unit" --since "$since" --no-pager)
  if grep -q 'deposit bridge ON' <<<"$log" && grep -q 'vault address (mainnet)' <<<"$log" && systemctl is-active --quiet "$unit"; then ok=1; break; fi
done
grep -E 'note tree|re-seed|vault address|deposit bridge ON|panicked|HALT|cannot be read' <<<"$log" | cut -c1-220 | head -20 || true
if [ $ok = 1 ] && systemctl is-active --quiet zyn-lightd; then
  echo "== NU8 build running ($want_node). Backups: $node.bak-$stamp, $lightd.bak-$stamp, $state/pre-nu8-$stamp/"
  echo "   Re-seed progress:  journalctl -u $unit -f | grep 'note trees synced'"
  echo "   Rollback: install -m755 $node.bak-$stamp $node && install -m755 $lightd.bak-$stamp $lightd && systemctl restart zyn-lightd $unit"
else
  echo "!! $unit or zyn-lightd did not come back in 3 minutes; restoring both" >&2
  install -m755 "$node.bak-$stamp" "$node"; install -m755 "$lightd.bak-$stamp" "$lightd"
  systemctl restart zyn-lightd "$unit"; exit 1
fi
REMOTE
