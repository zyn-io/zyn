#!/usr/bin/env bash
# NU8 for the mainnet vault's custodians. Since 3,685,000 (17 Dec) a custodian
# built before NU8 refuses to sign a spend under NU8's branch id (0x42e13092
# on testnet showed it: exit 38 waited a day on custodian 03). Mainnet ZEC
# exits need every custodian (ZYN_CUSTODY_EXIT_SIGNERS=all), anchors two.
#
# The build: zyn-custodian from tag deployed/mainnet-nu8-2026-12-17 (51ec284),
# the same line the mainnet node runs.
#
#   share 01  Hetzner  zyn-custodian-main (aarch64)  — this script
#   share 03  Windows  WSL zyn, zyn-custodian-main (x86_64) — this script
#   share 02  the Air  :8213 (aarch64-darwin) — by hand, see the end
#
# Only zyn-custodian-main changes. On Hetzner /usr/local/bin/zyn-custodian also
# runs zyn-btc-custodian@1-3 and zyn-treasury-custodian, so the new build goes
# to its own path, /usr/local/bin/zyn-custodian-mainnet-nu8, and a drop-in
# (nu8.conf) points zyn-custodian-main at it. The old binary is not touched.
# On failure the drop-in is removed and the unit restarted on the old binary.
#
#   ops/custodians-nu8-mainnet.sh ~/.zyn/nu8/zyn-custodian.aarch64-linux.mainnet-nu8 \
#                                 ~/.zyn/nu8/zyn-custodian.x86_64-linux.mainnet-nu8
set -euo pipefail
arm_src=${1:?path to the aarch64-linux zyn-custodian built from deployed/mainnet-nu8-2026-12-17}
x86_src=${2:?path to the x86_64-linux zyn-custodian built from deployed/mainnet-nu8-2026-12-17}
want_arm=18b77a878846a4de25d4844537da415bc2b7b953004a514bd6c1d94f1c2cf06f
want_x86=e5709154dc1043ab8303c30d4858d912ec8cf54d549b138854f9df7630e17cf2
hetzner=root@168.119.53.39
windows=(-J "$hetzner" -p 2222 tobia@127.0.0.1)
for pair in "$arm_src $want_arm" "$x86_src $want_x86"; do
  set -- $pair
  have=$(shasum -a 256 "$1" | cut -d' ' -f1)
  [ "$have" = "$2" ] || { echo "!! $1 is not the reviewed build (sha256 $have)" >&2; exit 1; }
done

# Runs on the host as root: install beside the old binary, point the unit at it,
# wait for "serving on", roll back on failure.
install_remote='
set -euo pipefail
src=$1 want=$2
unit=zyn-custodian-main
bin=/usr/local/bin/zyn-custodian-mainnet-nu8
dropin=/etc/systemd/system/$unit.service.d/nu8.conf
[ "$(sha256sum "$src" | cut -d" " -f1)" = "$want" ] || { echo "!! copy on host differs" >&2; exit 1; }
install -m 755 "$src" "$bin"
since=$(date "+%Y-%m-%d %H:%M:%S")
mkdir -p "$(dirname "$dropin")"
printf "[Service]\nExecStart=\nExecStart=%s\n" "$bin" > "$dropin"
systemctl daemon-reload
systemctl restart "$unit"
for _ in $(seq 1 30); do
  if journalctl -u "$unit" --since "$since" --no-pager | grep -q "serving on"; then
    echo "ok  $(hostname) $unit on $(systemctl show -p ExecStart --value "$unit" | grep -o "path=[^ ;]*")"
    journalctl -u "$unit" --since "$since" --no-pager | grep "serving on" | tail -1 | cut -c1-160
    exit 0
  fi
  sleep 2
done
echo "!! $(hostname): no \"serving on\" in 60 s; back to the old binary" >&2
journalctl -u "$unit" --since "$since" --no-pager | tail -20 >&2
rm -f "$dropin"; systemctl daemon-reload; systemctl restart "$unit"
exit 1
'

step=$(mktemp); trap 'rm -f "$step"' EXIT
printf '%s' "$install_remote" > "$step"

echo "== Hetzner, share 01"
scp -q "$arm_src" "$hetzner:/root/zyn-custodian.mainnet-nu8"
scp -q "$step" "$hetzner:/root/custodian-nu8-install.sh"
ssh -o BatchMode=yes "$hetzner" bash /root/custodian-nu8-install.sh /root/zyn-custodian.mainnet-nu8 "$want_arm"

echo "== Windows WSL zyn, share 03"
scp -q -o "ProxyJump=$hetzner" -P 2222 "$x86_src" tobia@127.0.0.1:D:/zyn/bin/zyn-custodian.mainnet-nu8
scp -q -o "ProxyJump=$hetzner" -P 2222 "$step" tobia@127.0.0.1:D:/zyn/bin/custodian-nu8-install.sh
ssh -o BatchMode=yes "${windows[@]}" wsl -d zyn -u root -- bash /mnt/d/zyn/bin/custodian-nu8-install.sh /mnt/d/zyn/bin/zyn-custodian.mainnet-nu8 "$want_x86"

cat <<'AIR'
== The Air, share 02 (:8213), by hand:
  copy ~/.zyn/nu8/zyn-custodian.aarch64-darwin.mainnet-nu8 to the Air, check its
  sha256 (0afd6984…), stop the mainnet custodian, keep its binary as
  *.bak-<date>, put the new one in its place, start it, and look for
  "serving on 127.0.0.1:8213" in its log.
AIR
