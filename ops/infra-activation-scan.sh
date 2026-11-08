#!/usr/bin/env bash
# The activation scan (DECISIONS §194.4; docs/ROLLOUT-INFRA.md, phase 5).
#
#   ops/infra-activation-scan.sh <testnet|mainnet> [--execute] [--lead-hours N] [--probe-from E]
#
# On the chain's sequencer host it runs zyn-activation-scan, which replays that
# chain's own journal from genesis with the node's own decode path (as a
# replica does) and reports, for every gated rule, which historical records
# would have gone differently under it: the listing price cap, listing
# nullifiers, the ciphertext cap, credit items and the floor, unbacked credit
# staying unbacked, the exit rules and the witness ops. It must reach the
# chain's latest anchor root, or it proposes nothing. It then proposes an
# activation epoch: the first epoch after a lead time (default 72 h at the
# fastest epoch the chain has sealed at), rounded up, so every follower can
# be on the new build first; and a Zcash height for OUTPUT_REFS_FROM above the
# tip and the bridge cursor.
#
# It SETS NOTHING. The constants are compiled into objectvm and zynzapd. The
# flow is:
#   1. this scan            -> $STATE_DIR/proposal-<net>.txt (and the report on screen)
#   2. you set the constants it names, in the files it names, update the tests
#      that pin them, run the tests, commit
#   3. ops/infra-rollout.sh 5 <net> --execute
#      checks the build's constants against the proposal, refuses an epoch
#      nearer than 12 h, installs every follower first and the sequencer last
#   4. ops/infra-rollout.sh 5c <net> --execute, once the epoch has passed
# Testnet first; mainnet's proposal comes from mainnet's own journal.
#
# A dry run is the default: it reads the host and prints the scan it would
# run. --execute uploads the scan (read-only on the host; nice'd) and runs it.
set -euo pipefail
cd "$(dirname "$0")/.."
# shellcheck source=ops/lib/infra-rollout-lib.sh
. ops/lib/infra-rollout-lib.sh

net=${1:-}
[ $# -gt 0 ] && shift
DRY=1 LEAD=72 PROBE_FROM=0
while [ $# -gt 0 ]; do
  case $1 in
    --execute) DRY=0 ;;
    --lead-hours) LEAD=${2:?}; shift ;;
    --probe-from) PROBE_FROM=${2:?}; shift ;;
    *) die "unknown option $1" ;;
  esac
  shift
done
[[ $LEAD =~ ^[0-9]+$ ]] && [ "$LEAD" -ge 24 ] || die "--lead-hours is at least 24 (every follower goes first, testnet before mainnet)"
topology "$net"
kv() { awk -v k="$1=" 'index($0, k) == 1 { print substr($0, length(k) + 1); exit }' <<<"$2"; }
sh=${SEQ%%:*} su=${SEQ#*:}
STAGE=/root/zyn-rollout-scan-$STAMP
out=/root/zyn-activation-$CHAIN-$STAMP.txt
[ "$DRY" = 1 ] && say "== DRY RUN: the activation scan of $NET (chain $CHAIN) on $sh. Add --execute to run it."

info=$(ro "$sh" "$R_PROBE_UNIT" "$su" ZYN_DATA_DIR ZYN_EPOCH_SECS ZYN_MAX_IO) || die "cannot read $SEQ"
[ "$(kv active "$info")" = active ] || die "$SEQ is not active"
data=$(kv env.ZYN_DATA_DIR "$info")
[ -n "$data" ] || die "$SEQ has no ZYN_DATA_DIR in its environment: cannot tell where its journal is"
ispath "$data" || die "$SEQ's ZYN_DATA_DIR is not a plain absolute path"
epoch_secs=$(numor "$(kv env.ZYN_EPOCH_SECS "$info")" 10)
max_io=$(numor "$(kv env.ZYN_MAX_IO "$info")" 16)
health=$(ro "$sh" "$R_SEQ_HEALTH" "$su" "$SEQ_RPC" "$data" "$CHAIN") || { printf '%s\n' "$health" | grep FAIL >&2; die "$SEQ is not healthy; scan a healthy chain"; }
tip=$(kv epoch "$health")
anchor=$(kv anchor "$health")
[[ $tip =~ ^[0-9]+$ ]] || die "cannot read the node's epoch"
if [ -z "$anchor" ] || [ "${anchor#*:}" = None ]; then
  [ "$NET" = testnet ] || die "mainnet has no anchor to check the replay against"
  warn "no anchor on $NET: the replay is not checked against a published root"
  anchor=""
fi
zf=$(ro "$sh" "$R_ZCASH_FACTS" "$ZEBRA_PORT" "$data" "$CHAIN" || true)
ztip=$(numor "$(kv zcash_tip "$zf")") cursor=$(numor "$(kv bridge_cursor "$zf")")
[ -n "$ztip" ] || warn "the Zcash tip did not answer on $sh (Zebra on $ZEBRA_PORT): the proposed OUTPUT_REFS_FROM rests on the bridge cursor alone, and phase 5 refuses until the tip answers"
[ -z "$anchor" ] || [[ $anchor =~ ^[0-9]+:[0-9a-f]{64}$ ]] || die "the node's latest anchor is not <epoch>:<64 hex>: $(printf '%s' "$anchor" | cut -c1-80)"
say "  node $SEQ: epoch $tip, data $data, ZYN_EPOCH_SECS $epoch_secs, latest anchor ${anchor:-none}"
say "  Zcash tip ${ztip:-unknown}, bridge cursor ${cursor:-none}"

IFS= read -r -d '' R_RUN_SCAN <<'REMOTE' || true
# zyn-rollout:run-scan
set -u
bin=$1 data=$2 chain=$3 tip=$4 maxio=$5 esecs=$6 lead=$7 ztip=$8 cursor=$9 expect=${10} out=${11} from=${12}
args="scan --data $data --chain $chain --tip-epoch $tip --max-io $maxio --epoch-secs $esecs --lead-hours $lead --probe-from $from --out $out"
[ -n "$ztip" ] && args="$args --zcash-tip $ztip"
[ -n "$cursor" ] && args="$args --bridge-cursor $cursor"
[ -n "$expect" ] && args="$args --expect-root $expect"
nice -n 19 "$bin" $args
REMOTE
IFS= read -r -d '' R_CAT <<'REMOTE' || true
# zyn-rollout:cat-proposal
set -eu
cat "$1"
rm -f "$1"
REMOTE

triple=$(host_triple "$sh")
if [ "$DRY" = 1 ]; then
  say "  [dry-run] build: $ZYN_CARGO zigbuild --release --target $triple -p zynzapd --bin zyn-activation-scan"
else
  "$ZYN_CARGO" zigbuild --release --target "$triple" -p zynzapd --bin zyn-activation-scan || die "build failed"
fi
bin=target/$triple/release/zyn-activation-scan
upload "$sh" "$bin" "$STAGE/zyn-activation-scan" || die "upload to $sh failed"
mut "$sh" "the scan (read-only; replays the whole journal, may take long)" "$R_RUN_SCAN" \
  "$STAGE/zyn-activation-scan" "$data" "$CHAIN" "$tip" "$max_io" "$epoch_secs" "$LEAD" "$ztip" "$cursor" "$anchor" "$out" "$PROBE_FROM" \
  || { rsh "$sh" "$R_CLEAN_STAGE" "$STAGE" >/dev/null 2>&1 || true; die "the scan stopped; nothing was proposed"; }
if [ "$DRY" = 1 ]; then
  say "  [dry-run] the proposal would be copied to $STATE_DIR/proposal-$NET.txt"
  exit 0
fi
mkdir -p "$STATE_DIR"; chmod 700 "$STATE_DIR"
rsh "$sh" "$R_CAT" "$out" > "$STATE_DIR/proposal-$NET-$STAMP.txt" || die "cannot copy the proposal back"
rsh "$sh" "$R_CLEAN_STAGE" "$STAGE" >/dev/null 2>&1 || true
grep -q '^format=1$' "$STATE_DIR/proposal-$NET-$STAMP.txt" || die "the proposal that came back is not one"
cp "$STATE_DIR/proposal-$NET-$STAMP.txt" "$STATE_DIR/proposal-$NET.txt"
say
say "== proposal: $STATE_DIR/proposal-$NET.txt (kept as proposal-$NET-$STAMP.txt)"
say "   Nothing was set. Set the constants it names, rebuild, commit, then:"
say "   ops/infra-rollout.sh 5 $NET          (a dry run; --execute to install)"
