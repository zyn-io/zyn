#!/usr/bin/env bash
# Rehearse bringing in an outside custodian, on one machine, on a devnet
# (docs/CUSTODIAN.md, "The ceremony"). Nothing here touches a network beyond
# 127.0.0.1, a real share, or a chain.
#
#   ops/custodian/rehearse-ceremony.sh [--keep]
#
# It plays the real steps with the real binaries:
#   1. today's vault: 2-of-3, shares 01 02 03 (zyn-ceremony, a devnet key);
#   2. the new vault: a distributed key generation over a relay (zyn-dkg), with
#      team shares 01 and 02 and the OUTSIDE custodian as 03; share 03 of
#      today's vault takes no part, which is how a team share is retired.
#      Each participant prints the fingerprint, they compare, each confirms;
#   3. a ceremony where one participant confirms a different fingerprint:
#      that one keeps no share;
#   4. the checks before anyone funds it: one share per directory, the same
#      public.bin and the same address everywhere, a new address;
#   5. three custodians start on the new shares, answering one coordinator key
#      for one chain; a directory holding two shares is refused.
# The sweep from today's vault to the new one needs Zcash: it is the testnet
# drill in CUSTODIAN.md, for the user.
set -euo pipefail
keep=0; [ "${1:-}" = --keep ] && keep=1
repo=$(cd "$(dirname "$0")/../.." && pwd)
bin=${ZYN_BIN:-$repo/target/debug}
for b in zyn-dkg zyn-ceremony zyn-custodian; do
  if [ ! -x "$bin/$b" ]; then
    echo "== building $b"
    (cd "$repo" && CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$repo/target} CARGO_PROFILE_DEV_DEBUG=0 cargo build -q -p zynzapd --bin "$b")
  fi
done
w=$(mktemp -d "${TMPDIR:-/tmp}/zyn-ceremony-rehearsal.XXXXXX")
pids=()
cleanup() { for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done; wait 2>/dev/null || true; [ $keep = 1 ] && echo "kept $w" || rm -rf "$w"; }
trap cleanup EXIT
fail() { echo "REHEARSAL FAILED: $*" >&2; exit 1; }
ok() { echo "  ok  $*"; }
free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }
sum() { (sha256sum "$1" 2>/dev/null || shasum -a 256 "$1") | cut -d' ' -f1; }

echo "== 1. today's vault (devnet, 2-of-3)"
ZYN_NETWORK=testnet "$bin/zyn-ceremony" zcash 2 3 "$w/old" > "$w/old.addr" 2> "$w/old.log"
old_addr=$(head -1 "$w/old.addr")
[ "$(ls "$w/old"/share-*.bin | wc -l | tr -d ' ')" = 3 ] || fail "the old ceremony did not write three shares"
ok "address ${old_addr:0:24}…, shares 01 02 03"

# run_ceremony <name> <wrong index or 0>: a relay and three participants
run_ceremony() {
  local name=$1 wrong=$2 port d i fp
  d="$w/$name"; mkdir -p "$d"
  port=$(free_port)
  ZYN_DKG_LISTEN=127.0.0.1:$port "$bin/zyn-dkg" relay 3 2> "$d/relay.log" & pids+=($!)
  for _ in $(seq 50); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.1; done
  for i in 1 2 3; do
    # Each participant waits for its operator to type the fingerprint.
    ( while [ ! -s "$d/confirm-$i" ]; do sleep 0.1; done; cat "$d/confirm-$i" ) |
      "$bin/zyn-dkg" join 127.0.0.1:$port $i 2 3 "$d/share-$i" > "$d/join-$i.out" 2> "$d/join-$i.log" &
    eval "join_$i=$!"
  done
  for _ in $(seq 300); do
    [ "$(grep -l 'ceremony fingerprint' "$d"/join-*.log 2>/dev/null | wc -l | tr -d ' ')" = 3 ] && break
    sleep 0.1
  done
  fps=$(grep -ho 'ceremony fingerprint [0-9a-f-]*' "$d"/join-*.log | awk '{print $3}' | sort -u)
  [ "$(echo "$fps" | wc -l | tr -d ' ')" = 1 ] && [ -n "$fps" ] || fail "$name: the participants printed different fingerprints: $fps"
  fp=$fps
  echo "  the three read out: $fp"
  for i in 1 2 3; do
    if [ "$i" = "$wrong" ]; then echo "0000-0000-0000-0000-0000" > "$d/confirm-$i"; else echo "$fp" > "$d/confirm-$i"; fi
  done
  for i in 1 2 3; do eval "wait \$join_$i" || true; done
}

echo "== 2. the new vault: team 01, team 02, outside custodian 03"
run_ceremony new 0
for i in 1 2 3; do
  n=$(ls "$w/new/share-$i"/share-*.bin 2>/dev/null | wc -l | tr -d ' ')
  [ "$n" = 1 ] || fail "participant $i holds $n shares (one each)"
  [ -f "$w/new/share-$i/public.bin" ] || fail "participant $i has no public.bin"
done
ok "each participant holds exactly one share"
p1=$(sum "$w/new/share-1/public.bin"); p2=$(sum "$w/new/share-2/public.bin"); p3=$(sum "$w/new/share-3/public.bin")
[ "$p1" = "$p2" ] && [ "$p2" = "$p3" ] || fail "public.bin differs between participants"
ok "public.bin identical (sha256 ${p1:0:16}…)"
a1=$("$bin/zyn-dkg" address "$w/new/share-1" testnet); a2=$("$bin/zyn-dkg" address "$w/new/share-2" testnet); a3=$("$bin/zyn-dkg" address "$w/new/share-3" testnet)
[ "$a1" = "$a2" ] && [ "$a2" = "$a3" ] || fail "the participants derive different addresses"
[ "$a1" != "$old_addr" ] || fail "the new vault has the old address"
ok "one address everywhere, ${a1:0:24}…, and not the old one"
for i in 1 2 3; do
  for f in "$w/new/share-$i"/share-*.bin; do
    p=$(stat -c %a "$f" 2>/dev/null || stat -f %Lp "$f"); [ "$p" = 600 ] || fail "$f is mode $p"
  done
done
ok "shares are owner-only (600)"

echo "== 3. a participant who confirms a different fingerprint keeps nothing"
run_ceremony mismatch 3
[ -z "$(ls "$w/mismatch/share-3"/share-*.bin 2>/dev/null)" ] || fail "participant 3 kept a share after a wrong confirmation"
grep -q "fingerprints differ" "$w/mismatch/join-3.log" || fail "participant 3 did not say why"
ok "participant 3 wrote no share: $(grep -o 'the fingerprints differ[^;]*' "$w/mismatch/join-3.log" | head -1)"

echo "== 4. custodians on the new shares"
"$bin/zyn-custodian" keygen "$w/coordinator.key" > "$w/coordinator.pub" 2>/dev/null
coord=$(cat "$w/coordinator.pub")
for i in 1 2 3; do
  port=$(free_port); eval "cport_$i=$port"
  ZYN_CUSTODY_SHARE="$w/new/share-$i" ZYN_CUSTODY_LISTEN=127.0.0.1:$port ZYN_CUSTODY_COORDINATORS=$coord ZYN_CUSTODY_CHAIN=212 \
    "$bin/zyn-custodian" 2> "$w/custodian-$i.log" & pids+=($!)
done
for i in 1 2 3; do
  for _ in $(seq 100); do grep -q "serving on" "$w/custodian-$i.log" && break; sleep 0.1; done
  grep -q "serving on" "$w/custodian-$i.log" || fail "custodian $i did not start: $(cat "$w/custodian-$i.log")"
  grep -q "answering only chain 212 requests signed by coordinator $coord" "$w/custodian-$i.log" || fail "custodian $i answers someone else"
done
ok "three custodians serve, each answering one coordinator key for chain 212"
mkdir -p "$w/two"; cp "$w/new/share-1"/share-*.bin "$w/new/share-2"/share-*.bin "$w/new/share-1/public.bin" "$w/two/"
if ZYN_CUSTODY_SHARE="$w/two" ZYN_CUSTODY_LISTEN=127.0.0.1:$(free_port) ZYN_CUSTODY_COORDINATORS=$coord ZYN_CUSTODY_CHAIN=212 \
   "$bin/zyn-custodian" 2> "$w/two.log"; then fail "a custodian served a directory with two shares"; fi
grep -q "holds 2 zcash shares" "$w/two.log" || fail "the two-share refusal did not say why: $(cat "$w/two.log")"
ok "a directory with two shares is refused"
if ZYN_CUSTODY_SHARE="$w/new/share-1" ZYN_CUSTODY_LISTEN=127.0.0.1:$(free_port) ZYN_CUSTODY_CHAIN=212 "$bin/zyn-custodian" 2> "$w/nocoord.log"; then
  fail "a custodian started without a coordinator list"
fi
ok "a custodian without ZYN_CUSTODY_COORDINATORS refuses to start"

echo "== 5. retiring the old vault's share 03"
echo "  share 03 took no part in the new ceremony, so it holds nothing of the new vault."
echo "  On a real vault: sweep the old vault to the new address (CUSTODIAN.md, testnet first),"
echo "  confirm the old vault is empty, then destroy share 03 and its paper copy."
rm -f "$w/old"/share-*03*.bin 2>/dev/null || true
echo
echo "REHEARSAL PASSED"
