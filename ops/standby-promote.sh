#!/usr/bin/env bash
# Promote the standby: turn a caught-up replica into the chain's sequencer
# (DECISIONS §32.8; design docs/superpowers/specs/2026-11-08-standby-sequencer-design.md;
# RUNBOOK §5h-bis).
#
#   ops/standby-promote.sh --env <file>                 dry run (the default)
#   ops/standby-promote.sh --env <file> --execute --custody-rotated
#
# Run it ON THE STANDBY BOX, as the user that will run the new node. It does
# not ssh anywhere, it starts no service and it moves no money. It checks,
# then runs `zyn-standby plan` (dry run) or `zyn-standby promote`, and prints
# what to do next.
#
# <file> holds the settings, one `export NAME=value` per line (mode 0600):
#
#   ZYN_CHAIN_ID          26460 (mainnet) or 212
#   ZYN_REPLICA_DIR       the replica's ZYN_REPLICA_DIR on this box
#   ZYN_DATA_DIR          the new sequencer's data directory (must not exist yet)
#   ZYN_DA_MIRRORS        url|token,…  every mirror the OLD sequencer read, with
#                         NEW tokens: rotate ZYN_MIRROR_TOKEN on each mirror first
#   ZYN_DA_MIRRORS_RETIRED url|token,… the same mirrors with the tokens the OLD
#                         box held; each must now refuse its token (--execute)
#   ZYN_DA_KEY            the DA key (opens sealed journals)
#   ZYN_FENCE_KEYS        the fence public keys (hex, comma-separated)
#   ZYN_FENCE_KEY         path to the fence key file that signs the handoff
#   ZYN_SEQUENCER_KEY     path to this box's NEW sequencer key file
#   ZYN_STANDBY_ROTATED_AT the Zcash height at which the custody step below finished:
#                         required with --execute on 26460. The Zcash scan waits until
#                         nothing the old sequencer signed before it can still land
#                         (rotation + 120 blocks + ZYN_CONFIRMATIONS)
#   ZYN_FENCE_MAX_LEASE_SECS  not on 26460 (fixed at 600 there): the longest lease any
#                         node of the chain may hold; the promotion waits it out
#                         whatever the old node's setting was
#   ZYN_VAULT_FVK, ZYN_ZEBRA_HOST, ZYN_ZEBRA_PORT, ZYN_NETWORK
#                         the vault viewing key and a Zcash node: required on 26460
#   ZYN_VAULT_NOTES       directory with the vault note trees (notes-<id>-*.tree),
#                         restored from the backup (ops/backup-restore.sh): required
#                         with the Zcash check, so an exact no-change spend is seen
#   ZYN_FENCE_TERM        optional: the pin followers hold now, if any (<term>:<id>)
#   ZYN_STANDBY_TUNNELS_ENV  the standby's own custody tunnels (ops/standby-tunnels.sh,
#                         RUNBOOK §5h-quater): checked idle before, brought up after.
#                         Required on 26460 with --execute
#   ZYN_EXTRA_JOURNAL     optional: the old box's journal/chain-<id> directory,
#                         if its disk was recovered
#   ZYN_OLD_RPC           optional: the old sequencer's JSON-RPC, to see if it answers
#   ZYN_BIN               where the binaries are (default: ~/.zyn/bin, then PATH)
#
# Flags:
#   --execute             promote, instead of the dry run
#   --custody-rotated     you have done the custody step below (required with --execute)
#   --old-answers-ok      promote although ZYN_OLD_RPC still answers (it is fenced
#                         by the handoff and the lease, but read the runbook first)
set -euo pipefail

env_file="" execute=0 custody=0 old_ok=0
while [ $# -gt 0 ]; do
  case "$1" in
    --env) env_file=${2:-}; shift 2 ;;
    --execute) execute=1; shift ;;
    --custody-rotated) custody=1; shift ;;
    --old-answers-ok) old_ok=1; shift ;;
    -h|--help) sed -n '2,40p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
[ -n "$env_file" ] || { echo "usage: $0 --env <file> [--execute --custody-rotated]" >&2; exit 2; }
[ -r "$env_file" ] || { echo "cannot read $env_file" >&2; exit 2; }
perm=$(stat -c %a "$env_file" 2>/dev/null || stat -f %Lp "$env_file")
case "$perm" in 600|400) ;; *) echo "$env_file is mode $perm; make it 600 (it names key files)" >&2; exit 2 ;; esac
# shellcheck disable=SC1090
. "$env_file"

fail() { echo "PREFLIGHT FAILED: $*" >&2; exit 1; }
ok() { echo "  ok  $*"; }

bin_dir=${ZYN_BIN:-$HOME/.zyn/bin}
find_bin() { if [ -x "$bin_dir/$1" ]; then echo "$bin_dir/$1"; else command -v "$1" || true; fi; }
standby=$(find_bin zyn-standby)
node=$(find_bin zyn-object-node)

echo "== preflight"
[ -n "$standby" ] || fail "zyn-standby not found in $bin_dir or PATH"
[ -n "$node" ] || fail "zyn-object-node not found in $bin_dir or PATH"
ok "binaries: $standby, $node"
for v in ZYN_CHAIN_ID ZYN_REPLICA_DIR ZYN_DATA_DIR ZYN_DA_MIRRORS ZYN_FENCE_KEYS ZYN_FENCE_KEY ZYN_SEQUENCER_KEY; do
  [ -n "${!v:-}" ] || fail "$v is not set in $env_file"
done
if [ "$ZYN_CHAIN_ID" = 26460 ]; then
  for v in ZYN_DA_KEY ZYN_VAULT_FVK ZYN_ZEBRA_HOST ZYN_VAULT_NOTES; do
    [ -n "${!v:-}" ] || fail "$v is required on mainnet"
  done
  [ "${ZYN_STANDBY_SKIP_ZCASH_CHECK:-}" != yes ] || fail "the Zcash check cannot be skipped on mainnet"
fi
ok "settings present (values not shown)"
[ ! -e "$ZYN_DATA_DIR" ] || [ -z "$(ls -A "$ZYN_DATA_DIR" 2>/dev/null)" ] || fail "$ZYN_DATA_DIR exists and is not empty"
ok "data directory $ZYN_DATA_DIR is free"
for f in "$ZYN_FENCE_KEY" "$ZYN_SEQUENCER_KEY"; do
  [ -r "$f" ] || fail "cannot read key file $f"
  p=$(stat -c %a "$f" 2>/dev/null || stat -f %Lp "$f")
  [ "$p" = 600 ] || [ "$p" = 400 ] || fail "$f is mode $p; key files are 600"
done
fence_pub=$("$standby" pubkey "$ZYN_FENCE_KEY")
seq_pub=$("$standby" pubkey "$ZYN_SEQUENCER_KEY")
case ",$ZYN_FENCE_KEYS," in *",$fence_pub,"*) ok "fence key $fence_pub is one of ZYN_FENCE_KEYS" ;; *) fail "ZYN_FENCE_KEY's public half is not in ZYN_FENCE_KEYS" ;; esac
ok "new sequencer key $seq_pub"
seen="$ZYN_REPLICA_DIR/chain-$ZYN_CHAIN_ID.seen"
[ -s "$seen" ] || fail "$seen is missing: run the replica with ZYN_REPLICA_DIR until it has verified the chain"
replica_top=$(tail -n 1 "$seen" | awk '{print $1}')
ok "replica has verified through epoch $replica_top"

# Every mirror must answer, and the replica must be at the top of each index.
IFS=',' read -r -a mirror_list <<< "$ZYN_DA_MIRRORS"
for m in "${mirror_list[@]}"; do
  url=${m%%|*}
  top=$(curl -fsS -m 15 "$url/chain-$ZYN_CHAIN_ID/index" | tail -n 1 | awk '{print $1}') || fail "mirror $url does not answer: the handoff must reach every mirror the old sequencer reads"
  [ "$top" = "$replica_top" ] || fail "mirror $url's index ends at epoch $top, the replica at $replica_top: let the replica catch up (or find out why the mirror is ahead)"
  case "$m" in *"|"*) ;; *) fail "mirror $url has no |token: the handoff cannot be published to it" ;; esac
  ok "mirror $url at epoch $top"
done

# The old box's mirror tokens. Until every mirror refuses them, the old box
# (or whoever holds its disk) can overwrite the index after the handoff.
echo "== mirror tokens"
if [ -z "${ZYN_DA_MIRRORS_RETIRED:-}" ]; then
  [ "$execute" != 1 ] || fail "ZYN_DA_MIRRORS_RETIRED is not set: list every mirror with the token the old box held, rotate each, then run again"
  echo "  !!  ZYN_DA_MIRRORS_RETIRED is not set; --execute needs it"
elif tokens=$("$standby" check-mirrors 2>&1); then
  printf '%s\n' "$tokens" | sed 's/^/  ok  /'
else
  [ "$execute" != 1 ] || fail "$tokens"
  echo "  !!  $tokens"
  echo "      rotate ZYN_MIRROR_TOKEN on that mirror and restart it, put the new token in ZYN_DA_MIRRORS"
fi

echo "== the standby's custody tunnels"
tunnels="$(cd "$(dirname "$0")" && pwd)/standby-tunnels.sh"
if [ -n "${ZYN_STANDBY_TUNNELS_ENV:-}" ]; then
  # Idle until now: this box must not already reach the custodians, or two
  # coordinators could talk to them at once.
  "$tunnels" --env "$ZYN_STANDBY_TUNNELS_ENV" --check-idle || fail "the standby's custody tunnels are not idle (above)"
else
  if [ "$execute" = 1 ] && [ "$ZYN_CHAIN_ID" = 26460 ]; then
    fail "ZYN_STANDBY_TUNNELS_ENV is not set: the custody tunnels end on the old box, so the new node could neither anchor nor pay (RUNBOOK §5h-quater)"
  fi
  echo "  !!  ZYN_STANDBY_TUNNELS_ENV is not set: the custody tunnels end on the old box"
fi

if [ -n "${ZYN_OLD_RPC:-}" ]; then
  if st=$(curl -fsS -m 10 -H 'content-type: application/json' -d '{"jsonrpc":"2.0","id":1,"method":"zyn_status"}' "$ZYN_OLD_RPC" 2>/dev/null); then
    echo "  !!  the old sequencer still answers: $(printf '%s' "$st" | tr ',' '\n' | grep -E '"(epoch|fence|term)"' | tr '\n' ' ')"
    if [ "$execute" = 1 ] && [ "$old_ok" != 1 ]; then
      fail "the old sequencer answers. Stop it (or cut it off) first; or, if it runs this release with ZYN_FENCE_KEYS, pass --old-answers-ok and it fences itself on the handoff"
    fi
  else
    ok "the old sequencer does not answer at ZYN_OLD_RPC"
  fi
fi

cat <<EOF
== custody (by hand, before --execute)
  The vault fence is the custodians' coordinator list. On EACH custodian (Hetzner 01,
  Air 02, Windows 03), in its environment file:
    ZYN_CUSTODY_COORDINATORS = the standby's coordinator public key ONLY for the
                               sequencer slot; the old sequencer's key removed
  then restart that custodian. At least two of three must be done before the new
  node anchors or pays: with one sequencer key per custodian, two keys can never
  both reach the threshold. Rotate every other coordinator key that lived on the
  old box too (bridges, zyn-claim, zyn-team-vote).
  Print the standby's coordinator public key with: zyn-custodian pubkey <its key file>
  The custody tunnels end on the old box. This box's own are idle until --execute
  brings them up (ZYN_STANDBY_TUNNELS_ENV, RUNBOOK §5h-quater). On each custodian,
  after the coordinator key: stop its tunnel to the old box, start its standby tunnel.
  Mirror tokens: every ZYN_DA_MIRRORS token must be new (checked above).
EOF

if [ "$execute" != 1 ]; then
  echo "== plan (dry run)"
  "$standby" plan
  echo
  echo "Nothing was written or published. To promote: $0 --env $env_file --execute --custody-rotated"
  exit 0
fi
[ "$custody" = 1 ] || fail "--execute needs --custody-rotated: do the custody step above first"
if [ "${ZYN_CHAIN_ID:-}" = 26460 ] && [ -z "${ZYN_STANDBY_ROTATED_AT:-}" ]; then
  fail "ZYN_STANDBY_ROTATED_AT: the Zcash height at which the custody rotation finished (zyn-standby promote refuses without it on 26460)"
fi

echo "== promote"
"$standby" promote

if [ -n "${ZYN_STANDBY_TUNNELS_ENV:-}" ]; then
  echo "== the standby's custody tunnels go live"
  set +e
  "$tunnels" --env "$ZYN_STANDBY_TUNNELS_ENV" --up
  rc=$?
  set -e
  case $rc in
    0) ;;
    3) echo "  The handoff is published and the node waits out the lease anyway. Ask each custodian's operator" \
            "to check the handoff (zyn-standby terms), switch ZYN_CUSTODY_COORDINATORS and start its standby tunnel;" \
            "then: $tunnels --env $ZYN_STANDBY_TUNNELS_ENV --status" ;;
    *) echo "  !!  standby-tunnels.sh --up failed ($rc): run it again by hand before the node anchors or pays" ;;
  esac
fi

cat <<EOF

== next
  1. Start the node on this box with the SAME settings as the old sequencer, plus:
       ZYN_DATA_DIR=$ZYN_DATA_DIR
       ZYN_SEQUENCER_KEY=$ZYN_SEQUENCER_KEY
       ZYN_FENCE_KEYS=<as above>  ZYN_DA_MIRRORS=<as above, the NEW tokens>
       ZYN_FENCE_TERM=<the line printed above>
       ZYN_CUSTODY_CLIENT_KEY=<this box's coordinator key file>
     It takes no intent until the lease wait printed above has passed.
  2. Confirm:   curl -s -d '{"jsonrpc":"2.0","id":1,"method":"zyn_status"}' http://127.0.0.1:<port>
     must show "term":<new term>, "fence":"held", and epoch = base + 1.
  3. Confirm the old one is fenced: if it can run at all, its log says
     "fenced: term <new term>" and its data directory holds chain-$ZYN_CHAIN_ID.halted.
  4. Every replica and signer: set ZYN_FENCE_KEYS, ZYN_REPLICA_DIR and the
     ZYN_FENCE_TERM line printed above, restart, and check its log for
     "term <new term> — sequencer $seq_pub". The old sequencer's env gets
     ZYN_FENCE_TERM too: it then refuses to start.
  5. Point DNS / the gateway at this box.
EOF
