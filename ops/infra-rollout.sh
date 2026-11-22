#!/usr/bin/env bash
# The rollout of `hardening` and the infra streams (DECISIONS §194; docs/ROLLOUT-INFRA.md).
#
#   ops/infra-rollout.sh <phase> <testnet|mainnet> [--execute] [--yes] [options]
#   ops/infra-rollout.sh status
#
# A DRY RUN IS THE DEFAULT. It reads the hosts (read-only checks run for real),
# prints every change it would make, and the order it would restore them in.
# Nothing changes without --execute.
#
# Phases, each separately runnable and resumable (a unit already on the build
# with the same env is left alone and only checked again):
#   0  preflight   versions, sealing, ZynScan agrees, replicas agree, mirrors,
#                  custodians' files, clocks, free disk; --execute also takes backups
#   1  followers   mirrors, then replicas (ZYN_REPLICA_DIR, ZYN_FENCE_KEYS)
#   2  custody     custodians one at a time, then the coordinator, in one window:
#                  CU-2 env and pinned ZYN_CUSTODIANS, chmod 600 on the shares, the
#                  CU-1 policy in observe mode; a signing round on testnet, a
#                  round-one-only check on mainnet (spends nothing). The Air: printed.
#   2air           mainnet, after the Air was done by hand: all three answer round one,
#                  and a real anchor signs with none of them failing round one
#   2a   anchor    testnet, when phase 2 saw no anchor in its window (nothing to
#                  anchor yet): a real anchor past phase 2's, signed since its
#                  restart with no upgraded custodian failing a round. 2e, 3 and
#                  later need it. Rerun until it passes
#   2e  enforce    the spend policy to enforce, after ENFORCE_AFTER_DAYS of clean observe
#                  (every custodian's own log, read back to its observe start: no
#                  would-refuse, refusal or blind signing). One custodian at a time,
#                  each proven to sign a real anchor under enforce before the next,
#                  and never one while fewer than the threshold of the others answer
#   3  sequencer   fencing on the node (term 0, no ZYN_FENCE_TERM pin), then ZynScan
#   3b backup      zyn-backup on the sequencer host (hourly, sealed to an offline
#                  key, off the box); passes once one backup opens here and
#                  matches its manifest (--backup-from, --backup-identity)
#   4  alerts      ops/alerts-setup.sh for this net's host, and a test alert with a
#                  code you confirm (--alert-code). After phase 1; on mainnet before 2
#   5  activate    the consensus build (constants from the activation scan's
#                  proposal): every follower first, the sequencer last
#   5c confirm     after the activation epoch: ZynScan and the replicas still agree
#
# Gates follow every step; a failed gate puts that phase back (reverse order).
# A gate on a log reads only lines written after the step it gates.
# Testnet first, always: a mainnet phase needs the same phase passed on testnet
# with the same commit (phase 5 and 5c too: one activation commit carries both
# nets' constants), recorded in $STATE_DIR/state.log. On mainnet, 2e, 3, 3b, 5
# and 5c also need 2air: the vault does not go on with two shares.
#
# Options:
#   --execute              make the changes (asks before each step unless --yes)
#   --yes                  answer yes to every step question (YES=1 does the same)
#   --proposal <file>      phase 5: the activation proposal (default $STATE_DIR/proposal-<net>.txt)
#   --findings-reviewed    phase 5: the proposal's verdict is "review" and you read it
#   --backup-from <loc>    phase 3b: where backups land, as reached from here (a directory,
#                          rclone:<remote>:<path> or scp:<user>@<host>:<path>)
#   --backup-identity <f>  phase 3b: the offline key file (zyn-seal keygen) that opens them
#   --backup-signer <hex>  phase 3b: the sequencer host's backup signing key (zyn-seal
#                          signer-pubkey there); a backup opens only if that key signed it
#   --alert-code <code>    phase 4: the code the test alert carried, as you read it on
#                          your phone; it confirms the alerts reach you (mainnet phase 2
#                          needs that on both nets)
#   --single-replica-mainnet  phases 2 and 2e on mainnet with ONE trusted replica: sets
#                          ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA on the custodians (that
#                          replica's host and the coordinator together can invent exits
#                          up to the caps). Without it, they need two replicas, quorum two
#
# Files outside the repo, in $STATE_DIR (default ~/.zyn-rollout, mode 700):
#   state.log              what passed, failed or was restored, per net, phase and commit
#   fence-<net>.pub        the fence public key(s), comma-separated hex. Made OFFLINE:
#                          zyn-standby keygen <file> on a machine that is not a server,
#                          then zyn-standby pubkey <file> > fence-<net>.pub
#   proposal-<net>.txt     written by ops/infra-activation-scan.sh
set -euo pipefail
cd "$(dirname "$0")/.."
# shellcheck source=ops/lib/infra-rollout-lib.sh
. ops/lib/infra-rollout-lib.sh

# ============================================================================
# POLICY BLOCK: the custodian spend policy (CU-1). Every policy env var and
# file lives here, so a new round of the spend-policy stream changes only this
# block. Source: <brief dir>/spend-policy-report.md, "Env vars and files"
# (final, rounds 1 and 2; merged into infra at 8259974).
# ============================================================================
POLICY_MODE_FIRST=observe          # phase 2. observe signs and logs what it would refuse
POLICY_MAX_TX_ZAT=100000000        # 1 ZEC outflow per transaction (outputs + fee). User decision
POLICY_MAX_DAY_ZAT=200000000       # 2 ZEC rolling 24 h. User decision (vault loss <= 3 x this / 2 a day)
POLICY_MAX_FEE_DAY_ZAT=1000000     # 0.01 ZEC fees rolling 24 h. User decision
POLICY_FVK_FILE=viewing.hex        # ZYN_CUSTODY_VAULT_FVK = <share dir>/<this>, 0600, 192 hex chars
POLICY_FVK_CHARS=192
NODE_SPEND_OPS=on                  # the node sends spend requests (ops 9/10) instead of blind sighashes
# Who signs an exit payment (ZYN_CUSTODY_EXIT_SIGNERS, the same on the custodians
# and the node, or every exit is refused). all: every custodian, so an exit is
# paid once even with one custodian host taken; exits wait while any custodian
# is down (anchors do not). threshold: the old 2-of-3. USER DECISION
POLICY_EXIT_SIGNERS=all
POLICY_MAX_ANCHOR_FEE_DAY_ZAT=5000000   # anchors' own fee allowance, 0.05 ZEC per 24 h. User decision
ENFORCE_AFTER_DAYS=7               # phase 2e waits this long after phase 2 (a week of observe logs)
# Which replicas' exit attestations the custodians and the node trust, and how
# many must agree (ZYN_CUSTODY_REPLICA_KEYS / _QUORUM). Default: every replica
# phase 1 keyed on that net, all of them required. USER DECISION. On mainnet
# that is the WSL replica alone today, which lives beside share 03: WSL plus
# Contabo could then forge the attestation and sign with share 03. Add a
# second mainnet replica on another share host (REPLICAS in the topology
# block) and keep the quorum at all of them.
POLICY_REPLICA_QUORUM=all          # "all" or a number <= the number of keys
POLICY_ATTEST_MAX_AGE_SECS=        # empty = the binary's default (3600)
# A trusted Zcash view for lapses (ZYN_CUSTODY_ZEBRA), per custodian host:
# only WSL has a mainnet Zebra. Set from the topology block (CUSTODY_ZEBRA).
# The treasury share (ZYN_CUSTODY_TREASURY_SHARE, if a custodian holds one):
POLICY_TREASURY_COLLECTIONS=       # hex[,hex]; empty = no item claims allowed. User decision
# Left at the binary's defaults (set them here, in the env functions below, to change):
#   ZYN_CUSTODY_ATTEST_REQUIRE_ZCASH (yes on mainnet), ZYN_CUSTODY_TERMS_DIR (unset),
#   ZYN_CUSTODY_ZEBRA_USER/_PASSWORD (unset), ZYN_TREASURY_MAX_ITEMS_DAY (50),
#   ZYN_TREASURY_MAX_SERIAL (10000), ZYN_TREASURY_MAX_VALID_EPOCHS (10000),
#   ZYN_ZEC_ASSET on replicas (XZEC). The node's ZYN_DA_MIRRORS stays as it is:
#   attestations are read from it, and phase 0 checks it is set.
# Files the policy keeps beside the share. Backed up with the share (phase 0).
# shellcheck disable=SC2034  # documentation: what the backups keep
POLICY_FILES="outflow.jsonl outflow.created approvals fence treasury.jsonl treasury.created treasury.registered"
# Never set by this script, refused wherever found (env-stage refuses them too):
POLICY_FORBIDDEN="ZYN_CUSTODY_UNSAFE_BLIND_TREASURY_MAINNET ZYN_CUSTODY_UNSAFE_BLIND_SOL_BTC_MAINNET"
# The observe week on 26460: the custodian starts under observe only with
# ZYN_CUSTODY_UNSAFE_BLIND_MAINNET set exactly so (observe signs what it would
# refuse, which is no weaker than the blind signing it replaces). Phase 2 sets
# it on the mainnet custodians, and an hourly alert runs while it is set
# (zyn-blind-watch@<unit>.timer); 2e removes it, proves it gone from the file
# and the running process, and stops the alert. Never set anywhere else.
UNSAFE_BLIND_MAINNET=yes-sign-anything-the-coordinator-sends
# A mainnet custodian needs two replica keys at quorum two, or this override.
# Set only when you run phase 2 with --single-replica-mainnet (refused without).
UNSAFE_SINGLE_REPLICA=yes-one-replica-can-invent-exits
# Custodian log lines phase 2e reads (zyn-custody/src/spend_policy.rs, custodian.rs,
# zynzapd/src/bin/zyn-custodian.rs). Its start line under a policy, or without one:
POLICY_START='zyn-custodian: (spend policy |no spend policy|WARNING: mainnet custodian with NO SPEND POLICY)'
# It co-signed a spend it read (round two, under a policy):
POLICY_SIGNED='zyn-custodian: signed (an anchor|an exit) spend'
# Observe mode met something it would refuse (any "... signing anyway" line):
POLICY_WOULD_REFUSE='zyn-custodian: observe mode .*(would refuse|signing anyway)'
# Any refusal at all, of a spend, a round, a request or a blind op:
POLICY_REFUSED='zyn-custodian: refused'
# A blind signing: a coordinator still on the old ops, or misuse. Phase 2e counts
# it as a refusal (outside this rollout's own round-one checks, which it records).
POLICY_BLIND='zyn-custodian: signing a blind request'

# policy_custodian_env <mode> <share dir> <init ledger: yes|no> <replica keys> <quorum>
#   <fence keys> <zebra host:port or -> <own replica's attestation file or -> <treasury: yes|no>
# One change per line; "-KEY" unsets.
policy_custodian_env() {
  echo "ZYN_CUSTODY_POLICY=$1"
  echo "ZYN_CUSTODY_VAULT_FVK=$2/$POLICY_FVK_FILE"
  echo "ZYN_CUSTODY_MAX_TX_ZAT=$POLICY_MAX_TX_ZAT"
  echo "ZYN_CUSTODY_MAX_DAY_ZAT=$POLICY_MAX_DAY_ZAT"
  echo "ZYN_CUSTODY_MAX_FEE_DAY_ZAT=$POLICY_MAX_FEE_DAY_ZAT"
  echo "ZYN_CUSTODY_MAX_ANCHOR_FEE_DAY_ZAT=$POLICY_MAX_ANCHOR_FEE_DAY_ZAT"
  echo "ZYN_CUSTODY_EXIT_SIGNERS=$POLICY_EXIT_SIGNERS"
  echo "ZYN_CUSTODY_REPLICA_KEYS=$4"
  echo "ZYN_CUSTODY_REPLICA_QUORUM=$5"
  [ -z "$POLICY_ATTEST_MAX_AGE_SECS" ] || echo "ZYN_CUSTODY_ATTEST_MAX_AGE_SECS=$POLICY_ATTEST_MAX_AGE_SECS"
  echo "ZYN_FENCE_KEYS=$6"
  if [ "$7" != - ]; then echo "ZYN_CUSTODY_ZEBRA=$7"; fi
  if [ "$8" != - ]; then echo "ZYN_CUSTODY_ATTESTATIONS=$8"; fi
  if [ "$9" = yes ]; then
    echo "ZYN_TREASURY_POLICY=$1"
    [ -z "$POLICY_TREASURY_COLLECTIONS" ] || echo "ZYN_TREASURY_COLLECTIONS=$POLICY_TREASURY_COLLECTIONS"
    if [ "$1" = enforce ]; then echo "-ZYN_TREASURY_BLIND"; fi
  fi
  if [ "$1" = enforce ]; then echo "-ZYN_CUSTODY_BLIND"; fi   # blind ops: refused by default under enforce
  if [ "$CHAIN" = 26460 ]; then
    if [ "$1" = observe ]; then echo "ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=$UNSAFE_BLIND_MAINNET"; else echo "-ZYN_CUSTODY_UNSAFE_BLIND_MAINNET"; fi
    if [ "$SINGLE_REPLICA" = 1 ]; then echo "ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA=$UNSAFE_SINGLE_REPLICA"; else echo "-ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA"; fi
  fi
  if [ "$3" = yes ]; then echo "ZYN_CUSTODY_LEDGER_INIT=yes"; else echo "-ZYN_CUSTODY_LEDGER_INIT"; fi
}
SINGLE_REPLICA=0   # set by replica_trust when --single-replica-mainnet is given and needed
# policy_node_env <replica keys> <quorum>: the coordinator's side.
policy_node_env() {
  echo "ZYN_CUSTODY_SPEND_OPS=$NODE_SPEND_OPS"
  echo "ZYN_CUSTODY_EXIT_SIGNERS=$POLICY_EXIT_SIGNERS"
  echo "ZYN_CUSTODY_MAX_TX_ZAT=$POLICY_MAX_TX_ZAT"
  echo "ZYN_CUSTODY_REPLICA_KEYS=$1"
  echo "ZYN_CUSTODY_REPLICA_QUORUM=$2"
  [ -z "$POLICY_ATTEST_MAX_AGE_SECS" ] || echo "ZYN_CUSTODY_ATTEST_MAX_AGE_SECS=$POLICY_ATTEST_MAX_AGE_SECS"
}
# The replica's side: an attest key (made on its host by zyn-standby keygen),
# where it writes, and where it publishes (ZYN_REPLICA_ATTEST_MIRRORS holds a
# PUT token: you put it in the replica's env file by hand; phase 1 refuses
# until it is there).
REPLICA_ATTEST_KEY_DIR=/etc/zyn
# ============================================================================
# END POLICY BLOCK
# ============================================================================

# The TOPOLOGY BLOCK (hosts, units, ports per net) is in ops/lib/infra-rollout-lib.sh,
# shared with ops/infra-activation-scan.sh.

MAX_LEASE_SECS=600                 # the node refuses a longer ZYN_FENCE_LEASE_SECS on 26460
MIN_FREE_KB=$((5 * 1024 * 1024))   # 5 GB on every host
MAX_SKEW_SECS=30                   # custodians refuse requests 300 s off their clock
PREFLIGHT_MAX_AGE=$((12 * 3600))   # a phase needs a preflight of this commit, this recent
MIN_LEAD_HOURS=12                  # phase 5 refuses an activation nearer than this
ANCHOR_WAIT_TESTNET=1800 ANCHOR_WAIT_MAINNET=3600
# Testnet anchors only on demand (§164) unless the node has an idle interval:
# phase 2 gives a testnet node with none this one, so a quiet testnet still
# anchors, and 2a has an anchor to see.
TESTNET_ANCHOR_IDLE_SECS=21600

phase=${1:-}
case $phase in status) ;; *) net=${2:-} ;; esac
shift $(( $# < 2 ? $# : 2 ))
DRY=1 YES=${YES:-0} PROPOSAL="" REVIEWED=0 BACKUP_FROM="" BACKUP_IDENTITY="" BACKUP_SIGNER="" SINGLE_REPLICA_OK=0 ALERT_CODE=""
while [ $# -gt 0 ]; do
  case $1 in
    --execute) DRY=0 ;;
    --yes) YES=1 ;;
    --proposal) PROPOSAL=${2:?}; shift ;;
    --findings-reviewed) REVIEWED=1 ;;
    --backup-from) BACKUP_FROM=${2:?}; shift ;;
    --backup-identity) BACKUP_IDENTITY=${2:?}; shift ;;
    --backup-signer) BACKUP_SIGNER=${2:?}; shift ;;
    --single-replica-mainnet) SINGLE_REPLICA_OK=1 ;;
    --alert-code) ALERT_CODE=${2:?}; shift ;;
    *) die "unknown option $1" ;;
  esac
  shift
done

if [ "$phase" = status ]; then
  [ -f "$(state_file)" ] && cat "$(state_file)" || say "nothing recorded in $(state_file)"
  exit 0
fi
case $phase in 0|1|2|2a|2air|2e|3|3b|4|5|5c) ;; *) sed -n '2,/^set -euo pipefail/p' "$0" | sed '$d'; exit 2 ;; esac
topology "${net:-}"
STAGE=/root/zyn-rollout-$STAMP
if [ "$DRY" = 1 ]; then
  say "== DRY RUN of phase $phase on $NET (chain $CHAIN). Read-only checks run; nothing changes. Add --execute to do it."
else
  say "== phase $phase on $NET (chain $CHAIN), stamp $STAMP"
fi

# ------------------------------------------------------------ helpers
host_of() { echo "${1%%:*}"; }
unit_of() { echo "${1#*:}"; }
kv() { awk -v k="$1=" 'index($0, k) == 1 { print substr($0, length(k) + 1); exit }' <<<"$2"; }
fails=0
check() { # check <ok?> <message>
  if [ "$1" = 0 ]; then say "  ok    $2"; else say "  FAIL  $2"; fails=$((fails + 1)); fi
}
step() {
  [ "$DRY" = 1 ] && { say "-- $1"; return 0; }
  if [ "$YES" = 1 ]; then say "-- $1"; return 0; fi
  local a
  read -r -p "$1 -- go? [y/N] " a
  [ "$a" = y ] || die "stopped before: $1"
}
local_sha() { [ -f "$1" ] && shasum -a 256 "$1" | cut -d' ' -f1 || echo not-built; }
bin_path() { echo "target/$(host_triple "$1")/release/$2"; }

# build <host> <bin...>: release builds for the host's arch.
build() {
  local host=$1 triple args=""
  shift
  triple=$(host_triple "$host")
  for b in "$@"; do args="$args --bin $b"; done
  if [ "$DRY" = 1 ]; then
    say "  [dry-run] build: $ZYN_CARGO zigbuild --release --target $triple -p zynzapd$args"
    return 0
  fi
  # shellcheck disable=SC2086
  "$ZYN_CARGO" zigbuild --release --target "$triple" -p zynzapd $args || die "build failed"
  for b in "$@"; do [ -s "target/$triple/release/$b" ] || die "the build has no $b"; done
}

prereq_fail() {
  if [ "$DRY" = 1 ]; then say "  WOULD REFUSE: $*"; else die "$*"; fi
}
need_prior() { # need_prior <phase>
  local p=$1 commit l prev
  commit=$(git_commit)
  if [ "$DRY" = 0 ] && ! git_clean; then die "the working tree has uncommitted changes: commit them, so the build is the commit recorded"; fi
  if [ "$p" != 0 ]; then
    l=$(state_last "$NET" 0)
    if ! state_passed "$NET" 0 "$commit"; then
      prereq_fail "phase 0 has not passed on $NET for commit $commit: run ops/infra-rollout.sh 0 $NET --execute"
    elif [ "$(state_age_secs "$l")" -gt $PREFLIGHT_MAX_AGE ]; then
      prereq_fail "phase 0 on $NET is older than $((PREFLIGHT_MAX_AGE / 3600)) h: run it again"
    fi
  fi
  # Mainnet: the Air is done before anything relies on the vault again. Until
  # 2air passes (after the last phase 2, for the same coordinator key), the
  # vault has two working shares and no margin.
  if [ "$NET" = mainnet ] && [ -n "$AIR_ADDR" ]; then
    case $p in
      2e|3|3b|5|5c)
        if ! air_done; then prereq_fail "the Air is not done on mainnet: do its steps (phase 2 printed them), then ops/infra-rollout.sh 2air mainnet --execute"; fi ;;
    esac
  fi
  # Testnet: a phase 2 that saw no anchor in its window is proven by 2a before
  # anything builds on it.
  if [ "$NET" = testnet ]; then
    case $p in
      2e|3|3b|5|5c)
        if ! anchor_proven; then prereq_fail "phase 2 on testnet has not seen a real anchor yet: run ops/infra-rollout.sh 2a testnet --execute once the chain can anchor"; fi ;;
    esac
  fi
  # Mainnet custody (phase 2 runs the custodians blind-capable for the observe
  # week) only once alerts reach you: phase 4 passed on both relays' nets
  # (Hetzner's relay is testnet's phase 4, Contabo's mainnet's), each with a
  # test alert whose code you confirmed from your phone.
  if [ "$NET" = mainnet ] && [ "$p" = 2 ]; then
    alerts_delivered mainnet || prereq_fail "alerts first on mainnet: run phase 4 on mainnet, then confirm the code its test alert carried (ops/infra-rollout.sh 4 mainnet --execute --alert-code <code>)"
    alerts_delivered testnet || prereq_fail "alerts first on mainnet: Hetzner's relay (testnet phase 4) must be in and confirmed too (ops/infra-rollout.sh 4 testnet --execute --alert-code <code>); it carries the Hetzner custodian's alerts"
  fi
  # Testnet first, for every phase, with this very commit. Phase 5's build
  # carries both nets' constants (one activation commit), so mainnet's 5 and 5c
  # need testnet's 5c of the same commit.
  if [ "$NET" = mainnet ] && [ "$p" != 0 ] && [ "$p" != 2air ]; then
    case $p in
      5|5c) state_passed testnet 5c "$commit" || prereq_fail "testnet has not passed phase 5c with commit $commit: activate and confirm testnet with this build first" ;;
      *) state_passed testnet "$p" "$commit" || prereq_fail "testnet has not passed phase $p with commit $commit: testnet first, with this build" ;;
    esac
  fi
  case $p in 1) prev=0 ;; 2) prev=1 ;; 2a|2air|2e) prev=2 ;; 3) prev=2 ;; 3b) prev=3 ;; 4) prev=1 ;; 5) prev=3 ;; 5c) prev=5 ;; *) prev="" ;; esac
  if [ -n "$prev" ]; then
    if [ "$prev" = 5 ]; then
      l=$(state_last "$NET" 5)
      [ "$(awk '{print $4}' <<<"$l")" = installed ] || prereq_fail "phase 5 is not installed on $NET"
      grep -q " commit=$commit " <<<"$l " || prereq_fail "phase 5 on $NET was installed from another commit: confirm it with that commit"
    elif ! state_passed "$NET" "$prev"; then
      prereq_fail "phase $prev has not passed on $NET"
    fi
  fi
  if [ "$p" = 5 ] && ! state_passed "$NET" 4; then warn "phase 4 (alerts) has not passed on $NET: nothing will page you if phase 5 goes wrong later"; fi
  if [ "$p" = 2e ]; then
    l=$(state_last "$NET" 2)
    if [ -n "$l" ] && [ "$(state_age_secs "$l")" -lt $((ENFORCE_AFTER_DAYS * 86400)) ]; then
      prereq_fail "phase 2 on $NET passed less than $ENFORCE_AFTER_DAYS days ago: watch the observe logs first"
    fi
  fi
}
# alerts_delivered <net>: phase 4 passed there and its test alert's code was
# confirmed as received.
alerts_delivered() { state_passed "$1" 4 && [ "$(state_field "$(state_last "$1" 4)" delivered)" = yes ]; }
# anchor_proven: the last phase 2 on this net saw a real anchor, or 2a passed
# after it, for the same coordinator key.
anchor_proven() {
  local l2 la
  l2=$(state_last "$NET" 2)
  [ -n "$l2" ] || return 1
  [ "$(state_field "$l2" anchor)" != pending ] && return 0
  state_passed "$NET" 2a || return 1
  la=$(state_last "$NET" 2a)
  [[ $(awk '{print $1}' <<<"$la") > $(awk '{print $1}' <<<"$l2") ]] || [ "$(awk '{print $1}' <<<"$la")" = "$(awk '{print $1}' <<<"$l2")" ] || return 1
  [ -n "$(state_field "$l2" pub)" ] && [ "$(state_field "$la" pub)" = "$(state_field "$l2" pub)" ]
}
# air_done: 2air passed after the last phase 2 that passed on this net, with
# the coordinator key that phase 2 made.
air_done() {
  local l2 la
  state_passed "$NET" 2air || return 1
  l2=$(state_last "$NET" 2) la=$(state_last "$NET" 2air)
  [ -n "$l2" ] || return 1
  [[ $(awk '{print $1}' <<<"$la") > $(awk '{print $1}' <<<"$l2") ]] || [ "$(awk '{print $1}' <<<"$la")" = "$(awk '{print $1}' <<<"$l2")" ] || return 1
  [ -n "$(state_field "$l2" pub)" ] && [ "$(state_field "$la" pub)" = "$(state_field "$l2" pub)" ]
}

# ------------------------------------------------- apply and restore
APPLIED=()       # host|unit|stamp|mode|bin|envfile, in the order applied
GATE_LINES=""    # GATE lines of the last apply_unit
APPLY_UNKNOWN="" # set when a host's apply never reported: that unit is left to it
APPLY_NOOP=0     # set when the last apply_unit found the unit already as wanted
DRY_ADOPTED=""   # host|unit pairs a dry run would have given an env file (env-adopt)

# apply_unit <host> <unit> <local bin or -> <gate> <bad> <secs> [change ...]
apply_unit() {
  local host=$1 unit=$2 src=$3 gate=$4 bad=$5 secs=$6
  shift 6
  local info bin have want="-" staged="-" envfile="-" envnew="-" wantenv="-" out c rc mode script name first deadline
  info=$(ro "$host" "$R_PROBE_UNIT" "$unit") || { say "  FAIL  $host: cannot read $unit"; return 1; }
  [ "$(kv exists "$info")" = yes ] || { say "  FAIL  $host has no unit $unit"; return 1; }
  bin=$(kv bin "$info") have=$(kv sha "$info")
  ispath "$bin" || { say "  FAIL  $host: $unit runs '$(printf '%s' "$bin" | cut -c1-60)', not a plain absolute path"; return 1; }
  [ "$src" = - ] || want=$(local_sha "$src")
  if [ $# -gt 0 ]; then
    envfile=$(kv envfiles "$info")
    # A dry run moved nothing: the env file a run would have made.
    if [ -z "$envfile" ] && [ "$DRY" = 1 ]; then case " $DRY_ADOPTED " in *" $host|$unit "*) envfile=/etc/zyn/$unit.env ;; esac; fi
    case $envfile in ""|*,*) say "  FAIL  $host: $unit has ${envfile:-no} EnvironmentFile; one is needed to change its env"; return 1 ;; esac
    ispath "$envfile" || { say "  FAIL  $host: $unit's EnvironmentFile is not a plain absolute path"; return 1; }
    if [ "$DRY" = 1 ]; then
      mut "$host" "stage env for $unit in $envfile" "$R_ENV_STAGE" "$envfile" "$STAMP" "$@"
      envnew=$envfile.new-$STAMP
    else
      out=$(rsh "$host" "$R_ENV_STAGE" "$envfile" "$STAMP" "$@") || { printf '%s\n' "$out" | sed 's/^/   /'; return 1; }
      printf '%s\n' "$out" | sed 's/^/   /'
      if grep -q '^UNCHANGED' <<<"$out"; then envfile=-; else envnew=$(kv STAGED "$(sed 's/^STAGED /STAGED=/' <<<"$out")"); fi
    fi
    # The env the new process must run with: whole KEY=VALUE lines, one per
    # line (values such as ZYN_CUSTODIANS hold commas).
    wantenv=""
    for c in "$@"; do case $c in -*) ;; *) wantenv="$wantenv${wantenv:+
}$c" ;; esac; done
    [ -n "$wantenv" ] || wantenv=-
  fi
  local binarg=$bin
  if [ "$src" = - ] || [ "$have" = "$want" ]; then binarg=-; fi
  if [ "$binarg" = - ] && [ "$envfile" = - ]; then
    if [ "$(kv active "$info")" = active ]; then
      say "  ok    $host: $unit already runs this build with this env; checking it"
      APPLY_NOOP=1
      GATE_LINES=""
      if [ "$gate" != - ]; then
        local rest=$gate re
        while [ -n "$rest" ]; do
          re=${rest%% && *}
          if [ "$re" = "$rest" ]; then rest=""; else rest=${rest#* && }; fi
          out=$(ro "$host" "$R_LOG_WAIT" "$unit" - 30 "$re" "$bad") || { say "  FAIL  $host: $unit: $out"; return 1; }
          GATE_LINES="$GATE_LINES${GATE_LINES:+
}GATE ${out#OK }"
        done
      fi
      return 0
    fi
  fi
  if [ "$binarg" != - ]; then
    staged=$STAGE/$(basename "$src")
    upload "$host" "$src" "$staged" || { say "  FAIL  upload to $host"; return 1; }
  fi
  if [ "$DRY" = 1 ]; then
    say "  [dry-run] $host: apply $unit: binary ${binarg:--} ${want:+(sha256 $want)}, env $envfile, gate [$gate], refuse on [$bad]"
    say "            apply $(qargs "$unit" "$STAMP" "$binarg" "$staged" "$want" "$envfile" "$envnew" "$gate" "$bad" "$secs" "$wantenv")"
    APPLIED+=("$host|$unit|$STAMP|auto|$binarg|$envfile")
    GATE_LINES=""
    return 0
  fi
  say "  !! $unit on $host is being replaced; do not interrupt (the host finishes or restores by itself)"
  name=zyn-rollout-apply-$unit-$STAMP
  script=/root/.$name.sh
  # The apply runs as a transient unit on the host (systemd-run), not as a
  # child of this ssh session: neither ssh dropping nor wsl.exe returning
  # stops it. Its arguments are written into the script, never put on the
  # systemd-run command line (systemd would expand % and $ there).
  local starter
  starter="# zyn-rollout:apply-start
set -eu
script=$script name=$name
command -v systemd-run >/dev/null || { echo \"REFUSED no systemd-run on this host\"; exit 2; }
st=\$(systemctl is-active \"\$name\" 2>/dev/null || true)
case \$st in active|activating|deactivating|reloading) echo \"REFUSED \$name is already running\"; exit 2 ;; esac
[ ! -e \"\$script\" ] || { echo \"REFUSED \$script exists\"; exit 2; }
umask 077
cat > \"\$script\" <<'ZYNAPPLY'
set -- $(qargs "$unit" "$STAMP" "$binarg" "$staged" "$want" "$envfile" "$envnew" "$gate" "$bad" "$secs" "$wantenv")
$R_APPLY
ZYNAPPLY
cat > \"\$script.run\" <<'ZYNRUN'
s=\${0%.run}
bash \"\$s\" > \"\$s.log\" 2>&1
echo \$? > \"\$s.rc.t\" && mv -f \"\$s.rc.t\" \"\$s.rc\"
ZYNRUN
chmod 700 \"\$script\" \"\$script.run\"
systemd-run --unit=\"\$name\" --collect --quiet /bin/bash \"\$script.run\"
echo \"STARTED \$name\""
  out=$(rsh "$host" "$starter") || { printf '%s\n' "$out" | sed 's/^/   /'; say "  FAIL  could not start the apply on $host (nothing was changed)"; return 1; }
  grep -q "^STARTED $name$" <<<"$out" || { printf '%s\n' "$out" | sed 's/^/   /'; say "  FAIL  the apply did not start on $host (nothing was changed)"; return 1; }
  # Wait for the transient unit to end, however long its gate takes: never a
  # count of polls. Only a host silent for an hour past the gate's own time is
  # given up on, and then this unit is not touched.
  out="" deadline=$((SECONDS + secs + 3600))
  while :; do
    sleep "${POLL_SECS:-5}"
    out=$(rsh "$host" "$R_APPLY_POLL" "$script" "$name" || true)
    first=$(head -1 <<<"$out")
    case $first in RC\ *|LOST\ *) break ;; esac
    if [ $SECONDS -ge $deadline ]; then
      APPLY_UNKNOWN="$host:$unit"
      say "  FAIL  no result from $host for $unit after $((secs + 3600)) s. The apply may still run there:"
      say "        leave $unit alone until 'systemctl is-active $name' on $host says inactive, then read $script.log"
      return 1
    fi
  done
  printf '%s\n' "$out" | sed '1d; s/^/   [remote] /'
  mode=$(sed -n 's/^MODE //p' <<<"$out" | head -1)
  if [[ $first == LOST\ * ]]; then
    # It ended with no result (killed, or the host restarted): whatever it got
    # to is undone with the rest of the phase.
    say "  FAIL  the apply of $unit on $host ended without a result; it is restored with this phase"
    APPLIED+=("$host|$unit|$STAMP|${mode:-auto}|$binarg|$envfile")
    return 1
  fi
  rc=$(sed -n 's/^RC //p' <<<"$out" | head -1)
  if [ "$rc" = 0 ] && grep -q "^OK $unit$" <<<"$out"; then
    APPLIED+=("$host|$unit|$STAMP|${mode:-none}|$binarg|$envfile")
    GATE_LINES=$(grep '^GATE ' <<<"$out" || true)
    return 0
  fi
  if grep -q '^REFUSED' <<<"$out"; then say "  FAIL  $host refused before changing $unit"; fi
  if grep -q '^RESTORE-INCOMPLETE' <<<"$out"; then say "  !! $unit on $host did not come back on its previous binary and env: restore it by hand ($bin.bak-$STAMP, $envfile.bak-$STAMP)"; fi
  return 1
}

# host_now <host>: the host's clock, taken just before an action a log gate
# follows (R_HOST_NOW). In a dry run, the local clock.
host_now() {
  local o
  if [ "$DRY" = 1 ]; then date +%s; return 0; fi
  o=$(ro "$1" "$R_HOST_NOW") || { say "  FAIL  $1 did not say its time"; return 1; }
  o=$(kv now "$o")
  isnum "$o" || { say "  FAIL  $1 did not say its time"; return 1; }
  echo "$o"
}
# ere <text>: the text as an extended regex that matches only itself.
ere() { sed 's/[][\.*^$+?(){}|/]/\\&/g' <<<"$1"; }
# round1_bad <address...>: a coordinator log line saying one of these
# custodians failed a round (refused, unreachable, wrong answer).
round1_bad() {
  local a re="" x
  for a in "$@"; do
    x=$(ere "$a")
    re="${re:+$re|}round (one|two): ${x}[: ]|$x answered"
  done
  echo "${re:--}"
}

# rollback: undo this run's applies, last first.
rollback() {
  local i e host unit st mode bin envfile
  [ -z "$APPLY_UNKNOWN" ] || say "  !! $APPLY_UNKNOWN is left to its host (its apply never reported): not restored from here"
  [ ${#APPLIED[@]} -gt 0 ] || { say "  nothing to restore"; return 0; }
  if [ "$DRY" = 1 ]; then
    say "  [dry-run] if a gate fails from here on, this phase restores, in this order:"
  else
    say "== restoring phase $phase on $NET, last change first"
  fi
  for (( i=${#APPLIED[@]}-1; i>=0; i-- )); do
    e=${APPLIED[$i]}
    IFS='|' read -r host unit st mode bin envfile <<<"$e"
    mut "$host" "restore $unit" "$R_RESTORE_UNIT" "$unit" "$st" "$mode" "$bin" "$envfile" || say "  !! RESTORE of $unit on $host did not finish: restore it by hand ($bin.bak-$st, $envfile.bak-$st)"
  done
}
PHASE_CLEANUP=""  # host|file this phase put and a restore takes out (phase 5's activation hold)
# unapply <host> <unit>: this run's change to it stays, whatever fails later.
unapply() {
  local i keep=()
  for i in "${APPLIED[@]+"${APPLIED[@]}"}"; do
    case $i in "$1|$2|"*) ;; *) keep+=("$i") ;; esac
  done
  APPLIED=("${keep[@]+"${keep[@]}"}")
}
# rearm_blind_watch: after a 2e restore on 26460, every custodian whose env file
# sets ZYN_CUSTODY_UNSAFE_BLIND_MAINNET again (back on observe) gets its hourly
# alert back, and it must run.
rearm_blind_watch() {
  local e h u info ok=0
  [ "$phase" = 2e ] && [ "$CHAIN" = 26460 ] || return 0
  for e in $CUSTODIANS; do
    h=$(host_of "$e") u=$(unit_of "$e")
    info=$(ro "$h" "$R_PROBE_UNIT" "$u") || { say "  !! cannot read $e: check by hand that it does not sign blind without its alert"; ok=1; continue; }
    grep -q '^unsafe.ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=/' <<<"$info" || continue
    mut "$h" "the observe-week alert for $u again (it is back on observe)" "$R_BLIND_WATCH_ON" "$u" \
      || { say "  !! the observe-week alert for $u on $h did not start: start zyn-blind-watch@$u.timer by hand"; ok=1; }
  done
  return $ok
}
fail_phase() { # fail_phase <why>: restore, record, stop
  say "  FAIL  $*"
  if [ "$DRY" = 1 ]; then return 0; fi
  rollback
  rearm_blind_watch || true
  if [ -n "$PHASE_CLEANUP" ]; then
    mut "${PHASE_CLEANUP%%|*}" "take ${PHASE_CLEANUP#*|} out again" "$R_RM_FILE" "${PHASE_CLEANUP#*|}" || say "  !! remove ${PHASE_CLEANUP#*|} on ${PHASE_CLEANUP%%|*} by hand, or the old sequencer stops at the activation epoch"
  fi
  state_record "$NET" "$phase" restored "why=$(tr ' ' '_' <<<"$*" | cut -c1-120)"
  die "phase $phase on $NET failed and was restored: $*"
}

seq_health() { ro "$(host_of "$SEQ")" "$R_SEQ_HEALTH" "$(unit_of "$SEQ")" "$SEQ_RPC" "$SEQ_DATA" "$CHAIN" "${1:--}"; }  # [since]
seq_facts() { # sets SEQ_INFO, SEQ_DATA
  SEQ_INFO=$(ro "$(host_of "$SEQ")" "$R_PROBE_UNIT" "$(unit_of "$SEQ")" ZYN_DATA_DIR ZYN_EPOCH_SECS ZYN_MAX_IO ZYN_CUSTODIANS ZYN_CUSTODY_THRESHOLD ZYN_VAULT_PUBLIC ZYN_CUSTODY_CLIENT_KEY ZYN_CUSTODY_CHAIN ZYN_FENCE_KEYS ZYN_CUSTODY_SPEND_OPS ZYN_CUSTODY_EXIT_SIGNERS ZYN_FENCE_TERM ZYN_EXIT_REVEALS ZYN_ZEBRA_REVEALS ZYN_ANCHOR_IDLE_SECS "?ZYN_DA_MIRRORS") || die "cannot read $SEQ"
  SEQ_DATA=$(kv env.ZYN_DATA_DIR "$SEQ_INFO")
  ispath "$SEQ_DATA" || SEQ_DATA=""
  SEQ_USER=$(kv user "$SEQ_INFO")
  [[ $SEQ_USER =~ ^[a-z_][a-z0-9_-]*$ ]] || SEQ_USER=root
}
FK=""
fence_keys() { # sets FK; refuses (or, in a dry run, says it would) without a valid key file
  local f=$STATE_DIR/fence-$NET.pub
  FK="<fence-pubkey>"
  if [ ! -f "$f" ]; then
    prereq_fail "no $f: make the fence key OFFLINE (zyn-standby keygen <file> on a machine that is not a server), then put its public half (zyn-standby pubkey <file>) in $f"
    return 0
  fi
  FK=$(tr -d '[:space:]' < "$f")
  grep -qE '^[0-9a-f]{64}(,[0-9a-f]{64})*$' <<<"$FK" || { prereq_fail "$f is not comma-separated 64-hex public keys"; FK="<fence-pubkey>"; }
}
anchored_epoch() { kv anchored_epoch "$(seq_health || true)"; }

# ----------------------------------------------- custodian policy inputs
REPLICA_KEYS="" REPLICA_QUORUM=""
replica_trust() { # sets REPLICA_KEYS and REPLICA_QUORUM from phase 1's record on this net
  local n
  REPLICA_KEYS=$(state_field "$(state_last "$NET" 1)" replica_keys)
  if [ -z "$REPLICA_KEYS" ]; then
    prereq_fail "no replica attest keys recorded by phase 1 on $NET: run phase 1 again"
    REPLICA_KEYS="<replica-attest-keys>"
  fi
  n=$(tr ',' '\n' <<<"$REPLICA_KEYS" | grep -c .)
  if [ "$POLICY_REPLICA_QUORUM" = all ]; then REPLICA_QUORUM=$n; else REPLICA_QUORUM=$POLICY_REPLICA_QUORUM; fi
  [[ $REPLICA_QUORUM =~ ^[0-9]+$ ]] && [ "$REPLICA_QUORUM" -ge 1 ] && [ "$REPLICA_QUORUM" -le "$n" ] \
    || die "POLICY_REPLICA_QUORUM=$POLICY_REPLICA_QUORUM does not fit $n replica key(s)"
  # Mainnet custodians start only with two replica keys at quorum two, or with
  # ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA. That is your choice when you run it,
  # never a default.
  if [ "$NET" = mainnet ] && { [ "$n" -lt 2 ] || [ "$REPLICA_QUORUM" -lt 2 ]; }; then
    if [ "$SINGLE_REPLICA_OK" = 1 ]; then
      SINGLE_REPLICA=1
      warn "--single-replica-mainnet: the mainnet custodians get ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA. They trust $n replica key(s) at quorum $REPLICA_QUORUM ($REPLICAS, beside share 03): that host plus Contabo can invent exits up to the caps. Add a replica on another host (topology REPLICAS) and run phase 2 again without the flag."
    else
      prereq_fail "the mainnet custodians need two replica keys at quorum two ($n key(s), quorum $REPLICA_QUORUM): add a replica on another host (topology REPLICAS, phase 1 again), or run with --single-replica-mainnet to accept that one replica's host plus Contabo can invent exits up to the caps"
    fi
  fi
}
zebra_for() { # <host>: ZYN_CUSTODY_ZEBRA for a custodian there, or -
  local e
  for e in $CUSTODY_ZEBRA; do [ "${e%%=*}" = "$1" ] && { echo "${e#*=}"; return 0; }; done
  echo -
}
own_attestation() { # <host>: the attestation file of this net's replica on that host, or -
  local e info dir
  for e in $REPLICAS; do
    [ "$(host_of "$e")" = "$1" ] || continue
    info=$(ro "$1" "$R_PROBE_UNIT" "$(unit_of "$e")" ZYN_REPLICA_DIR) || continue
    dir=$(kv env.ZYN_REPLICA_DIR "$info")
    [ -n "$dir" ] && { echo "$dir/chain-$CHAIN.exits.att"; return 0; }
  done
  echo -
}
# custodian_changes <mode> <host> <probe info> <files facts>: the env one custodian gets.
custodian_changes() {
  local mode=$1 host=$2 info=$3 facts=$4 dir init=no treasury=no
  dir=$(kv env.ZYN_CUSTODY_SHARE "$info")
  grep -q '^ledger=present' <<<"$facts" || init=yes
  if [ -n "$(kv env.ZYN_CUSTODY_TREASURY_SHARE "$info")" ]; then
    treasury=yes
    [ "$(kv treasury_ledger "$TREASURY_FACTS")" = present ] || init=yes
  fi
  # The init switch is for the first start in observe (phase 2) only. A
  # custodian restarted later with it would start an empty ledger and forget
  # what it signed, which resets the caps: enforce never sets it.
  [ "$mode" = "$POLICY_MODE_FIRST" ] || init=no
  echo "ZYN_CUSTODY_COORDINATORS=$COORD_PUB${EXTRA_COORDINATORS:+,$EXTRA_COORDINATORS}"
  echo "ZYN_CUSTODY_CHAIN=$CHAIN"
  policy_custodian_env "$mode" "$dir" "$init" "$REPLICA_KEYS" "$REPLICA_QUORUM" "$FK" "$(zebra_for "$host")" "$(own_attestation "$host")" "$treasury"
}
CUSTODIAN_VARS="ZYN_CUSTODY_SHARE ZYN_CUSTODY_SOLANA_SHARE ZYN_CUSTODY_BITCOIN_SHARE ZYN_CUSTODY_TREASURY_SHARE ZYN_CUSTODY_COORDINATORS"
TREASURY_FACTS=""
# custodian_ready <entry> <info>: refuses a custodian this rollout cannot start
# safely (the reason in READY_WHY); reads its treasury share's files if it has one.
READY_WHY=""
custodian_ready() {
  local e=$1 info=$2 h
  h=$(host_of "$e")
  if [ "$NET" = mainnet ] && { [ -n "$(kv env.ZYN_CUSTODY_SOLANA_SHARE "$info")" ] || [ -n "$(kv env.ZYN_CUSTODY_BITCOIN_SHARE "$info")" ]; }; then
    READY_WHY="$e also holds a SOL or BTC share: on 26460 the new binary does not start without ZYN_CUSTODY_UNSAFE_BLIND_SOL_BTC_MAINNET, which this rollout never sets. Move that share to its own unit (no mainnet funds are behind it) first"
    return 1
  fi
  TREASURY_FACTS=""
  if [ -n "$(kv env.ZYN_CUSTODY_TREASURY_SHARE "$info")" ]; then
    TREASURY_FACTS=$(ro "$h" "$R_CUSTODIAN_FILES" "$(kv env.ZYN_CUSTODY_TREASURY_SHARE "$info")" "$(kv user "$info")") || { READY_WHY="cannot read $e's treasury share"; return 1; }
  fi
  return 0
}

# observe_week: on mainnet, phase 2 passed and 2e has not since (the custodians
# then run with ZYN_CUSTODY_UNSAFE_BLIND_MAINNET, as observe needs on 26460).
observe_week() {
  local l2 le
  [ "$NET" = mainnet ] && state_passed "$NET" 2 || return 1
  l2=$(state_last "$NET" 2) le=$(state_last "$NET" 2e)
  [ -z "$le" ] || [ "$(awk '{print $4}' <<<"$le")" != passed ] || [[ $(awk '{print $1}' <<<"$le") < $(awk '{print $1}' <<<"$l2") ]]
}
# unsafe_why <probe info>: the unsafe overrides found that are not expected
# now, or nothing. Expected: the observe week's ZYN_CUSTODY_UNSAFE_BLIND_MAINNET,
# and ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA when phase 2 was run with it.
unsafe_why() {
  local n why=""
  for n in $(sed -n 's/^unsafe\.\([A-Z_]*\)=.*/\1/p' <<<"$1" | sort -u); do
    case $n in
      ZYN_CUSTODY_UNSAFE_BLIND_MAINNET) observe_week && continue ;;
      ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA) [ "$(state_field "$(state_last "$NET" 2)" single_replica)" = yes ] && continue ;;
    esac
    why="$why $n"
  done
  echo "${why# }"
}

# ledger_off <host> <env file>: ZYN_CUSTODY_LEDGER_INIT out of the file, checked.
IFS= read -r -d '' R_ENV_HAS <<'REMOTE' || true
# zyn-rollout:env-has
grep -q "^$2=" "$1" && echo "has=yes" || echo "has=no"
REMOTE
ledger_off() {
  local h=$1 f=$2 out
  mut "$h" "unset ZYN_CUSTODY_LEDGER_INIT in $f (the first start made the ledger)" "$R_ENV_EDIT" "$f" "$STAMP" -ZYN_CUSTODY_LEDGER_INIT || return 1
  if [ "$DRY" = 1 ]; then say "  [dry-run] $h: gate: $f no longer holds ZYN_CUSTODY_LEDGER_INIT"; return 0; fi
  out=$(ro "$h" "$R_ENV_HAS" "$f" ZYN_CUSTODY_LEDGER_INIT) || return 1
  [ "$out" = has=no ] || return 1
  say "  ok    $f no longer holds ZYN_CUSTODY_LEDGER_INIT"
}

# ================================================================ phase 0
phase0() {
  need_prior 0
  local commit h u e info facts now skew free used p hosts="" s why
  commit=$(git_commit)
  say "== local"
  check "$( { git_clean && echo 0; } || echo 1)" "the tree is committed ($commit)"
  say "== sequencer $SEQ"
  seq_facts
  check "$([ "$(kv active "$SEQ_INFO")" = active ] && echo 0 || echo 1)" "$SEQ is active, runs $(kv bin "$SEQ_INFO") sha256 $(kv sha "$SEQ_INFO" | cut -c1-16)"
  check "$(ispath "$SEQ_DATA" && echo 0 || echo 1)" "its data directory is ${SEQ_DATA:-not a plain absolute path}"
  check "$([ -z "$(unsafe_why "$SEQ_INFO")" ] && echo 0 || echo 1)" "no unsafe override$( [ -z "$(unsafe_why "$SEQ_INFO")" ] || echo ": $(unsafe_why "$SEQ_INFO")")"
  check "$([ "$(kv set.ZYN_DA_MIRRORS "$SEQ_INFO")" = yes ] && echo 0 || echo 1)" "ZYN_DA_MIRRORS is set (fencing and exit attestations read it)"
  check "$([ -z "$(kv env.ZYN_FENCE_TERM "$SEQ_INFO")" ] && echo 0 || echo 1)" "no ZYN_FENCE_TERM pin (the rollout is at term 0, where it stays unset)"
  s=$(seq_health) && check 0 "sealing, books reconciled, not halted or fenced (epoch $(kv epoch "$s"), anchored $(kv anchored_epoch "$s"))" \
    || { printf '%s\n' "$s" | grep FAIL | sed 's/^/        /'; check 1 "the sequencer is healthy"; }
  local entries
  entries=$(kv env.ZYN_CUSTODIANS "$SEQ_INFO" | tr ',' '\n' | grep -c . || true)
  check "$([ "$entries" = "$CUSTODIAN_COUNT" ] && echo 0 || echo 1)" "ZYN_CUSTODIANS lists $entries custodian(s), the topology $CUSTODIAN_COUNT"
  say "== ZynScan $SCAN"
  ro "$(host_of "$SCAN")" "$R_SCAN_AGREES" "$(unit_of "$SCAN")" "$SCAN_PORT" 60 >/dev/null && check 0 "$SCAN agrees with the node" || check 1 "$SCAN agrees with the node"
  say "== mirrors"
  for e in $MIRRORS; do
    ro "$(host_of "$e")" "$R_MIRROR_GATE" "$(unit_of "$e")" "$MIRROR_PORT" "$CHAIN" >/dev/null && check 0 "$e serves chain-$CHAIN" || check 1 "$e serves chain-$CHAIN"
  done
  say "== replicas"
  local target
  target=$(kv anchored_epoch "$s")
  [ "$NET" != mainnet ] || [ "$(wc -w <<<"$REPLICAS")" -ge 2 ] || say "  --    the custodians will trust $(wc -w <<<"$REPLICAS" | tr -d ' ') replica ($REPLICAS), beside share 03: a drain path with Contabo. Your decision (POLICY_REPLICA_QUORUM; a second replica in REPLICAS)"
  for e in $REPLICAS; do
    info=$(ro "$(host_of "$e")" "$R_PROBE_UNIT" "$(unit_of "$e")" "?ZYN_REPLICA_ATTEST_MIRRORS") || info=""
    check "$([ "$(kv set.ZYN_REPLICA_ATTEST_MIRRORS "$info")" = yes ] && echo 0 || echo 1)" "$e: ZYN_REPLICA_ATTEST_MIRRORS (url|PUT token) is in its env file (you add it by hand)"
    check "$([ "$(kv active "$info")" = active ] && echo 0 || echo 1)" "$e is active, runs sha256 $(kv sha "$info" | cut -c1-16)"
    if [[ $target =~ ^[0-9]+$ ]] && [ "$target" -gt 0 ]; then
      ro "$(host_of "$e")" "$R_REPLICA_GATE" "$(unit_of "$e")" "$target" 120 >/dev/null && check 0 "$e verified through the last anchor ($target), no DISAGREES" || check 1 "$e verified through the last anchor ($target)"
    else
      check 1 "no anchor on $NET to check $e against"
    fi
  done
  say "== custodians"
  for e in $CUSTODIANS; do
    h=$(host_of "$e") u=$(unit_of "$e")
    # shellcheck disable=SC2086
    info=$(ro "$h" "$R_PROBE_UNIT" "$u" $CUSTODIAN_VARS ZYN_CUSTODY_CHAIN ZYN_CUSTODY_POLICY) || info=""
    check "$([ "$(kv active "$info")" = active ] && echo 0 || echo 1)" "$e is active, runs sha256 $(kv sha "$info" | cut -c1-16)"
    why=$(unsafe_why "$info")
    check "$([ -z "$why" ] && echo 0 || echo 1)" "$e: no unsafe override${why:+: $why is set}"
    if grep -q '^unsafe.ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=' <<<"$info" && [ -z "$why" ]; then
      say "  !!    $e runs with ZYN_CUSTODY_UNSAFE_BLIND_MAINNET (the observe week): it signs what its policy would refuse. Phase 2e takes it out"
    fi
    if custodian_ready "$e" "$info"; then check 0 "$e: no SOL or BTC share it could not start with on $NET"; else check 1 "$READY_WHY"; fi
    [ -z "$(kv env.ZYN_CUSTODY_TREASURY_SHARE "$info")" ] || say "  --    $e also holds a treasury share: phase 2 gives it ZYN_TREASURY_POLICY=$POLICY_MODE_FIRST"
    local dir
    dir=$(kv env.ZYN_CUSTODY_SHARE "$info")
    if [ -z "$dir" ]; then check 1 "$e has no ZYN_CUSTODY_SHARE (not a Zcash custodian?)"; continue; fi
    facts=$(ro "$h" "$R_CUSTODIAN_FILES" "$dir" "$(kv user "$info")") || facts="FAIL cannot read $dir"
    if grep -q '^FAIL' <<<"$facts"; then grep '^FAIL' <<<"$facts" | sed 's/^/        /'; check 1 "$e: share files"; else check 0 "$e: one share in $dir, readable by the unit"; fi
    check "$(grep -q '^viewing=present' <<<"$facts" && echo 0 || echo 1)" "$e: $POLICY_FVK_FILE beside the share (the policy needs it)"
    local chars
    chars=$(grep -oE 'chars=[0-9]+' <<<"$facts" | cut -d= -f2 || true)
    [ -z "$chars" ] || check "$([ "$chars" = "$POLICY_FVK_CHARS" ] && echo 0 || echo 1)" "$e: $POLICY_FVK_FILE holds $chars hex characters ($POLICY_FVK_CHARS expected)"
    hosts="$hosts $h"
  done
  if [ -n "$AIR_ADDR" ]; then say "  --    the Air ($AIR_ADDR on the coordinator) is not reachable from here: phase 2 prints its steps"; fi
  say "== hosts: clocks and free disk"
  for e in $SEQ $SCAN $MIRRORS $REPLICAS $CUSTODIANS; do hosts="$hosts $(host_of "$e")"; done
  for h in $(tr ' ' '\n' <<<"$hosts" | sort -u); do
    p=/
    [ "$h" = "$(host_of "$SEQ")" ] && p="/ $SEQ_DATA"
    # shellcheck disable=SC2086
    facts=$(ro "$h" "$R_HOST_FACTS" $p) || { check 1 "$h answers"; continue; }
    now=$(numor "$(kv now "$facts")" 0) skew=$(( $(date +%s) - now ))
    skew=${skew#-}
    check "$([ "$skew" -le $MAX_SKEW_SECS ] && echo 0 || echo 1)" "$h clock within $MAX_SKEW_SECS s of this machine (off by $skew s; on WSL after sleep: hwclock -s)"
    free=$(numor "$(kv "free_kb./" "$facts")" 0)
    check "$([ "${free:-0}" -ge $MIN_FREE_KB ] && echo 0 || echo 1)" "$h has $(( ${free:-0} / 1048576 )) GB free on / ($((MIN_FREE_KB / 1048576)) GB needed)"
    if [ "$h" = "$(host_of "$SEQ")" ] && [ -n "$SEQ_DATA" ]; then
      used=$(numor "$(kv "used_kb.$SEQ_DATA" "$facts")" 0) free=$(numor "$(kv "free_kb.$SEQ_DATA" "$facts")" 0)
      check "$([ "${free:-0}" -ge $(( ${used:-0} / 4 + MIN_FREE_KB )) ] && echo 0 || echo 1)" "$h has room beside $SEQ_DATA for its backup"
    fi
  done
  if [ $fails -gt 0 ]; then
    [ "$DRY" = 1 ] && { say "== preflight: $fails check(s) failed. Fix them before --execute."; return 0; }
    state_record "$NET" 0 failed "fails=$fails"
    die "preflight: $fails check(s) failed"
  fi
  say "== backups (on each host, under /root, owner-only)"
  step "take backups on every host of $NET"
  # The data directory without the journal holds chain-<id>.deposit-accounts (the
  # issued register), .exits-inflight, .bridge, .pending, .bridge-reveals,
  # .deposit-watch, .unattributed, .anchor-demand, .history and the note trees;
  # beside it: the exit reveals, the attributions and public.bin.
  # shellcheck disable=SC2046
  mut "$(host_of "$SEQ")" "back up the sequencer's env and state (not the journal)" "$R_BACKUP" "$STAMP-$(unit_of "$SEQ")" \
    $(kv envfiles "$SEQ_INFO" | tr ',' ' ') "$SEQ_DATA" $(kv env.ZYN_EXIT_REVEALS "$SEQ_INFO") $(kv env.ZYN_ZEBRA_REVEALS "$SEQ_INFO") "$(kv env.ZYN_VAULT_PUBLIC "$SEQ_INFO" | sed 's#^$#/var/lib/zyn/vault-public#')" \
    || die "the backup on $(host_of "$SEQ") failed"
  for e in $CUSTODIANS $REPLICAS $SCAN $MIRRORS; do
    h=$(host_of "$e") u=$(unit_of "$e")
    info=$(ro "$h" "$R_PROBE_UNIT" "$u" ZYN_CUSTODY_SHARE ZYN_REPLICA_DIR) || die "cannot read $e for its backup"
    # shellcheck disable=SC2046
    mut "$h" "back up $u (env$( [ -n "$(kv env.ZYN_CUSTODY_SHARE "$info")" ] && echo ", policy files and public.bin; never the share"))" "$R_BACKUP" "$STAMP-$u" \
      $(kv envfiles "$info" | tr ',' ' ') $(kv env.ZYN_CUSTODY_SHARE "$info") $(kv env.ZYN_REPLICA_DIR "$info") "unit:$u" || die "the backup of $u on $h failed"
  done
  # Every later apply runs as a transient unit started from an ssh session
  # that then ends (on WSL, wsl.exe returns too). Prove on each host that such
  # a unit runs to its end: started from one session, seen from the next.
  say "== hosts: a unit started from an ended session runs to its end"
  local dname
  for h in $(tr ' ' '\n' <<<"$hosts" | sort -u); do
    dname=zyn-rollout-detach-$h-$STAMP
    if [ "$DRY" = 1 ]; then mut "$h" "start $dname (it writes a file after 15 s)" "$R_DETACH_START" "$dname"; continue; fi
    s=$(rsh "$h" "$R_DETACH_START" "$dname") || check 1 "$h starts a transient unit: $s"
  done
  if [ "$DRY" = 0 ]; then
    for h in $(tr ' ' '\n' <<<"$hosts" | sort -u); do
      ro "$h" "$R_DETACH_CHECK" "zyn-rollout-detach-$h-$STAMP" >/dev/null && check 0 "$h: a unit started from an ended session ran to its end" \
        || check 1 "$h: a unit started from an ended session did not finish (the detached apply needs it: docs/ROLLOUT-INFRA.md, 'The detached apply')"
    done
    if [ $fails -gt 0 ]; then state_record "$NET" 0 failed "fails=$fails"; die "preflight: $fails check(s) failed"; fi
  fi
  state_record "$NET" 0 passed "seq_sha=$(kv sha "$SEQ_INFO" | cut -c1-16)"
  say "== preflight passed on $NET"
}

# ================================================================ phase 1
phase1() {
  need_prior 1
  local e h u target info dir key pub keys="" t
  fence_keys
  seq_facts
  target=$(anchored_epoch)
  # Before anything changes: every replica has somewhere to publish attestations.
  for e in $REPLICAS; do
    info=$(ro "$(host_of "$e")" "$R_PROBE_UNIT" "$(unit_of "$e")" "?ZYN_REPLICA_ATTEST_MIRRORS") || die "cannot read $e"
    if [ "$(kv set.ZYN_REPLICA_ATTEST_MIRRORS "$info")" != yes ]; then
      prereq_fail "$e has no ZYN_REPLICA_ATTEST_MIRRORS in $(kv envfiles "$info"): add ZYN_REPLICA_ATTEST_MIRRORS=<mirror url>|<PUT token> there by hand (the token is a secret this script never handles); without it the node gets no attestation and pays no exit"
    fi
  done
  # The mirror takes attestation files only with its own attest token (not its
  # write token): you put ZYN_MIRROR_ATTEST_TOKEN in its env file by hand, and
  # the replicas' ZYN_REPLICA_ATTEST_MIRRORS use that token.
  for e in $MIRRORS; do
    info=$(ro "$(host_of "$e")" "$R_PROBE_UNIT" "$(unit_of "$e")" "?ZYN_MIRROR_ATTEST_TOKEN") || die "cannot read $e"
    [ "$(kv set.ZYN_MIRROR_ATTEST_TOKEN "$info")" = yes ] \
      || prereq_fail "$e has no ZYN_MIRROR_ATTEST_TOKEN in $(kv envfiles "$info"): add one by hand (a new secret, not ZYN_MIRROR_TOKEN), and use it in each replica's ZYN_REPLICA_ATTEST_MIRRORS"
  done
  step "1: mirrors, then replicas, on $NET"
  for e in $MIRRORS; do
    h=$(host_of "$e") u=$(unit_of "$e")
    build "$h" zyn-mirror
    # The mirror serves both chains: every index it serves now must still be
    # there after. A chain's index appears with its first published bundle, so
    # one that has never anchored (mainnet, 21 Nov 2026) has none yet, and
    # that is no reason to stop; this net's own index must be there.
    served=""
    for c in 212 26460; do
      ro "$h" "$R_MIRROR_GATE" "$u" "$MIRROR_PORT" "$c" >/dev/null 2>&1 && served="$served $c"
    done
    case " $served " in *" $CHAIN "*) ;; *) fail_phase "$e does not serve chain-$CHAIN's index" ;; esac
    say "  ok    $e serves the index of chain(s)$served"
    # The fence keys: without them the mirror writes no handoff, and a promotion
    # cannot publish its term.
    apply_unit "$h" "$u" "$(bin_path "$h" zyn-mirror)" - - 60 "ZYN_FENCE_KEYS=$FK" || fail_phase "$e did not come back"
    # shellcheck disable=SC2086  # $served: chain ids, split on purpose
    ro "$h" "$R_MIRROR_GATE" "$u" "$MIRROR_PORT" $served || fail_phase "$e no longer serves chain(s)$served"
  done
  for e in $REPLICAS; do
    h=$(host_of "$e") u=$(unit_of "$e")
    info=$(ro "$h" "$R_PROBE_UNIT" "$u" ZYN_REPLICA_DIR) || fail_phase "cannot read $e"
    dir=$(kv env.ZYN_REPLICA_DIR "$info")
    [ -n "$dir" ] || dir=/var/lib/zyn/replica-$CHAIN
    ispath "$dir" || fail_phase "$e's ZYN_REPLICA_DIR is not a plain absolute path"
    build "$h" zyn-object-replica zyn-standby
    upload "$h" "$(bin_path "$h" zyn-standby)" "$STAGE/zyn-standby" || fail_phase "upload to $h"
    key=$REPLICA_ATTEST_KEY_DIR/replica-attest-$CHAIN-$u.key
    if [ "$DRY" = 1 ]; then
      mut "$h" "replica attest key $key (made once, 0600)" "$R_KEYGEN" "$STAGE/zyn-standby" "$key" "$(kv user "$info")"
      pub="<attest-pubkey-of-$u>"
    else
      pub=$(rsh "$h" "$R_KEYGEN" "$STAGE/zyn-standby" "$key" "$(kv user "$info")" | sed -n 's/^PUB //p')
      grep -qE '^[0-9a-f]{64}$' <<<"$pub" || fail_phase "no attest public key from $h"
    fi
    mut "$h" "make $dir for $u, writable to it" "$R_MKDIR_OWNED" "$dir" "$(kv user "$info")" "$u" || fail_phase "cannot make $dir on $h"
    t=$(host_now "$h") || fail_phase "cannot read the clock of $h"
    APPLY_NOOP=0
    apply_unit "$h" "$u" "$(bin_path "$h" zyn-object-replica)" "following sequencer handoffs && attesting chain $CHAIN's unpaid exits as replica $pub" \
      "DISAGREES|no ZYN_FENCE_KEYS|attestation not written|attestation not published" 120 \
      "ZYN_REPLICA_DIR=$dir" "ZYN_FENCE_KEYS=$FK" "ZYN_REPLICA_ATTEST_KEY=$key" || fail_phase "$e did not start as a fenced, attesting follower"
    # Nothing restarted (a rerun on a new commit): its verified line is from
    # this run of the unit, before now. Read the whole run.
    [ "$APPLY_NOOP" = 0 ] || t=-
    if [ "$DRY" = 1 ]; then
      say "  [dry-run] $h: gate: $u verifies through the last anchor (epoch ${target:-?}) within 90 min, never DISAGREES"
      say "  [dry-run] $(host_of "${MIRRORS%% *}"): gate: the mirror serves chain-$CHAIN/attest/$pub.bin within 30 min"
    elif [[ $target =~ ^[0-9]+$ ]]; then
      ro "$h" "$R_REPLICA_GATE" "$u" "$target" 5400 "$t" || fail_phase "$e did not verify through epoch $target after its restart"
      ro "$(host_of "${MIRRORS%% *}")" "$R_MIRROR_FILE" "$MIRROR_PORT" "chain-$CHAIN/attest/$pub.bin" 1800 || fail_phase "$e's attestation did not reach the mirror"
    else
      fail_phase "no anchored epoch on $NET to check $e against"
    fi
    keys="${keys:+$keys,}$pub"
  done
  rollback_plan
  state_record "$NET" 1 passed "replica_keys=$keys"
  say "== phase 1 done on $NET. The custodians and the node will trust replica key(s) $keys"
}
rollback_plan() { [ "$DRY" = 1 ] && rollback; return 0; }

# ================================================================ phase 2
COORD_PUB=""
# The start line names every share it holds: "share zcash <id> serving on" or
# "share zcash <id>, solana <id> serving on" (a treasury or bitcoin share too).
SHARE_RE='share zcash [0-9a-f]{64}(,| serving on)'
custodian_gate() { echo "$SHARE_RE && answering only chain $CHAIN requests signed by coordinator [0-9a-f, ]*$1"; }
# custodian_bad: start lines that put a custodian back. Every WARNING the
# custodian prints, except the ones this run chose: the single-replica one
# (--single-replica-mainnet) and the exit-signers one (POLICY_EXIT_SIGNERS=threshold).
custodian_bad() {
  local w="mainnet custodian with NO SPEND POLICY|mainnet treasury share|Solana/Bitcoin share"
  [ "$SINGLE_REPLICA" = 1 ] || w="$w|ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA"
  [ "$POLICY_EXIT_SIGNERS" = threshold ] || w="$w|ZYN_CUSTODY_EXIT_SIGNERS"
  echo "WARNING: ($w)|refusing|cannot|does not start"
}
share_id_of() { sed -n 's/^GATE share zcash \([0-9a-f]\{64\}\)[ ,].*/\1/p' <<<"$1" | head -1; }
# record_check <custody-check output>: the window it ran in (host clock), so
# phase 2e does not count the blind round ones it caused against anyone.
record_check() {
  local t0 t1
  t0=$(numor "$(kv T0 "$1")") t1=$(numor "$(kv T1 "$1")")
  if [ -n "$t0" ] && [ -n "$t1" ]; then state_record "$NET" check ran "window=$t0-$t1"; fi
  return 0
}
check_windows() { # this net's recorded check windows, "t0-t1,..."
  [ -f "$(state_file)" ] || return 0
  awk -v n="$NET" '$2 == n && $3 == "check" { for (i = 5; i <= NF; i++) if ($i ~ /^window=[0-9]+-[0-9]+$/) { v = $i; sub(/^window=/, "", v); printf "%s%s", (c++ ? "," : ""), v } }' "$(state_file)"
}
# custody_check <args for R_CUSTODY_CHECK after the unit>: run it on the
# coordinator ($sh, $su), record its window, print what it said.
custody_check() {
  local out rc
  out=$(ro "$sh" "$R_CUSTODY_CHECK" "$STAGE/zyn-custody-check" "$su" "$@") && rc=0 || rc=$?
  record_check "$out"
  printf '%s\n' "$out" | grep -v '^T[01]=' | sed 's/^/   /'
  return $rc
}
# pinned_addrs <ZYN_CUSTODIANS> [--all]: the addresses pinned to a 64-hex
# identifier (the custodians this script upgraded), or every address.
pinned_addrs() {
  local e all=${2:-}
  for e in $(tr ',' ' ' <<<"$1"); do
    if [ -n "$all" ] || ishex64 "${e#*@}"; then echo "${e%%@*}"; fi
  done
}
phase2() {
  need_prior 2
  local sh su e h u info dir facts ledger changes ids="" pinned="" who line addr id c wait out rc t_c a0 anchor=pending bad
  seq_facts
  fence_keys
  replica_trust
  sh=$(host_of "$SEQ") su=$(unit_of "$SEQ")
  build "$sh" zyn-custodian zyn-custody-check zyn-object-node
  for e in $CUSTODIANS; do build "$(host_of "$e")" zyn-custodian; done
  step "2: custody window on $NET: ${CUSTODIANS// / then }, then the coordinator $SEQ. Signing pauses until the coordinator is done"
  upload "$sh" "$(bin_path "$sh" zyn-custodian)" "$STAGE/zyn-custodian-tool" || die "upload"
  upload "$sh" "$(bin_path "$sh" zyn-custody-check)" "$STAGE/zyn-custody-check" || die "upload"
  # The key is owned by the user the node runs as, so the node can read it.
  if [ "$DRY" = 1 ]; then
    mut "$sh" "coordinator key $KEY_FILE (made once, 0600, owner ${SEQ_USER:-root})" "$R_KEYGEN" "$STAGE/zyn-custodian-tool" "$KEY_FILE" "$SEQ_USER"
    COORD_PUB="<coordinator-pubkey>"
  else
    COORD_PUB=$(rsh "$sh" "$R_KEYGEN" "$STAGE/zyn-custodian-tool" "$KEY_FILE" "$SEQ_USER" | sed -n 's/^PUB //p')
    ishex64 "$COORD_PUB" || die "no coordinator public key from $sh"
  fi
  say "  coordinator public key: $COORD_PUB"
  # Custodians, one at a time. A failure restores it and every one before it:
  # the old coordinator then has all its shares again.
  for e in $CUSTODIANS; do
    h=$(host_of "$e") u=$(unit_of "$e")
    # shellcheck disable=SC2086
    info=$(ro "$h" "$R_PROBE_UNIT" "$u" $CUSTODIAN_VARS) || fail_phase "cannot read $e"
    if [ -z "$(kv envfiles "$info")" ]; then
      # Its env is in Environment= lines only: into an env file first (the same env).
      if [ "$DRY" = 1 ]; then
        mut "$h" "move the Environment= lines of $u into /etc/zyn/$u.env (a drop-in reads it; the same env)" "$R_ENV_ADOPT" "$u"
        DRY_ADOPTED="$DRY_ADOPTED $h|$u"
        info=$(sed "s#^envfiles=\$#envfiles=/etc/zyn/$u.env#" <<<"$info")
      else
        say "  -- $h: move the Environment= lines of $u into /etc/zyn/$u.env (a drop-in reads it; the same env)"
        out=$(rsh "$h" "$R_ENV_ADOPT" "$u") || { printf '%s\n' "$out" | sed 's/^/   /'; fail_phase "could not give $u on $h an env file"; }
        printf '%s\n' "$out" | sed 's/^/   /'
        # shellcheck disable=SC2086
        info=$(ro "$h" "$R_PROBE_UNIT" "$u" $CUSTODIAN_VARS) || fail_phase "cannot read $e"
        case $(kv envfiles "$info") in *,*|"") fail_phase "$u on $h does not read one env file after the move" ;; */etc/zyn/$u.env) ;; *) fail_phase "$u on $h does not read /etc/zyn/$u.env after the move" ;; esac
      fi
    fi
    dir=$(kv env.ZYN_CUSTODY_SHARE "$info")
    ispath "$dir" || fail_phase "$e has no ZYN_CUSTODY_SHARE that is a plain absolute path"
    custodian_ready "$e" "$info" || fail_phase "$READY_WHY"
    facts=$(ro "$h" "$R_CUSTODIAN_FILES" "$dir" "$(kv user "$info")") || fail_phase "cannot read $dir on $h"
    ! grep -q '^FAIL' <<<"$facts" || fail_phase "$e: $(grep '^FAIL' <<<"$facts" | head -1)"
    grep -q '^viewing=present' <<<"$facts" || fail_phase "$e: no $POLICY_FVK_FILE in $dir (the policy cannot start without it)"
    mut "$h" "chmod 600 the share files of $u" "$R_CHMOD_SHARES" "$dir" || fail_phase "chmod on $h"
    [ -z "$(kv env.ZYN_CUSTODY_TREASURY_SHARE "$info")" ] || mut "$h" "chmod 600 the treasury share files of $u" "$R_CHMOD_SHARES" "$(kv env.ZYN_CUSTODY_TREASURY_SHARE "$info")" || fail_phase "chmod on $h"
    changes=()
    while IFS= read -r c; do changes+=("$c"); done < <(custodian_changes "$POLICY_MODE_FIRST" "$h" "$info" "$facts")
    ledger=yes; printf '%s\n' "${changes[@]}" | grep -qx 'ZYN_CUSTODY_LEDGER_INIT=yes' && ledger=no
    apply_unit "$h" "$u" "$(bin_path "$h" zyn-custodian)" "$(custodian_gate "$COORD_PUB")" "$(custodian_bad)" 90 "${changes[@]}" \
      || fail_phase "$e did not start under the new binary, CU-2 env and the $POLICY_MODE_FIRST policy"
    id=$(share_id_of "$GATE_LINES")
    [ "$DRY" = 1 ] && id="<identifier-of-$u>"
    [ -n "$id" ] || fail_phase "$e did not say its share identifier"
    say "  ok    $e is share $id"
    ids="$ids $id"
    if [ "$ledger" = no ]; then
      # The ledger now exists: take the init switch out at once, and prove it.
      ledger_off "$h" "$(kv envfiles "$info")" || fail_phase "ZYN_CUSTODY_LEDGER_INIT is still in $(kv envfiles "$info") on $h"
    fi
    if [ "$CHAIN" = 26460 ]; then
      # Observe on 26460 runs with ZYN_CUSTODY_UNSAFE_BLIND_MAINNET: an alert every
      # hour for as long as it does (2e takes it out and stops it).
      mut "$h" "an hourly alert while $u runs with ZYN_CUSTODY_UNSAFE_BLIND_MAINNET" "$R_BLIND_WATCH_ON" "$u" || fail_phase "could not start the observe-week alert for $u on $h"
    fi
  done
  # The coordinator: pin every address to what answers there.
  if [ "$DRY" = 1 ]; then
    say "  [dry-run] $sh: custody-check --who: each address of the node's ZYN_CUSTODIANS, pinned to the identifier that answers there; the Air's ${AIR_ADDR:-(none)} to @${AIR_PIN:-}"
    pinned="<address>@<identifier>,..."
  else
    who=$(ro "$sh" "$R_CUSTODY_CHECK" "$STAGE/zyn-custody-check" "$su" --who || true)
    printf '%s\n' "$who" | grep -v '^T[01]=' | sed 's/^/   /'
    local seen=""
    for addr in $(kv env.ZYN_CUSTODIANS "$SEQ_INFO" | tr ',' ' '); do
      addr=${addr%%@*}
      isaddr "$addr" || fail_phase "the node's ZYN_CUSTODIANS holds something that is not host:port"
      line=$(grep -E "^$(ere "$addr") " <<<"$who" | head -1)
      id=$(awk '{print $2}' <<<"$line")
      if [ -n "$AIR_ADDR" ] && [ "$addr" = "$AIR_ADDR" ]; then
        # Done by hand, last: pinned to its share index; phase 2air proves it.
        pinned="${pinned:+$pinned,}$addr@$AIR_PIN"
      elif ishex64 "$id" && grep -qw "$id" <<<"$ids"; then
        grep -qw "$id" <<<"$seen" && fail_phase "two addresses answer as $id"
        seen="$seen $id"
        pinned="${pinned:+$pinned,}$addr@$id"
      else
        fail_phase "$addr on $sh answers as ${id:-nobody}, which is none of the custodians just upgraded"
      fi
    done
    for id in $ids; do grep -qw "$id" <<<"$seen" || fail_phase "share $id answers at no address the coordinator lists"; done
  fi
  say "  pinned: ZYN_CUSTODIANS=$pinned"
  changes=("ZYN_CUSTODY_CLIENT_KEY=$KEY_FILE" "ZYN_CUSTODY_CHAIN=$CHAIN" "ZYN_CUSTODIANS=$pinned")
  while IFS= read -r c; do changes+=("$c"); done < <(policy_node_env "$REPLICA_KEYS" "$REPLICA_QUORUM")
  if [ "$NET" = testnet ] && [ -z "$(kv env.ZYN_ANCHOR_IDLE_SECS "$SEQ_INFO")" ]; then changes+=("ZYN_ANCHOR_IDLE_SECS=$TESTNET_ANCHOR_IDLE_SECS"); fi
  # The anchor gate reads only what the coordinator logs after its restart.
  t_c=$(host_now "$sh") || fail_phase "cannot read the clock of $sh"
  a0=$(numor "$(anchored_epoch)" 0)
  apply_unit "$sh" "$su" "$(bin_path "$sh" zyn-object-node)" "sealed epoch && anchors signed by [0-9]+ custodian" "HALT|halted|panicked|unsigned request refused" 300 "${changes[@]}" \
    || fail_phase "the coordinator $SEQ did not come back with the CU-2 env"
  # The no-spend check: round one only, as the coordinator.
  if [ "$DRY" = 1 ]; then
    say "  [dry-run] $sh: gate: zyn-custody-check (round one only, nothing signed): at least the threshold commits"
  else
    custody_check - || fail_phase "fewer than the threshold of custodians answer round one as this coordinator"
  fi
  # A real anchor, signed after the restart. A round failure of any share this
  # script upgraded fails it; on mainnet the Air's do not, since it stays on
  # its old binary until it is done by hand (2air proves it then).
  if [ "$NET" = testnet ]; then wait=$ANCHOR_WAIT_TESTNET; else wait=$ANCHOR_WAIT_MAINNET; fi
  if [ "$DRY" = 1 ]; then
    say "  [dry-run] $sh: gate: an anchor past epoch $a0 signs and is broadcast within $wait s of the restart, and no upgraded custodian fails a round"
  else
    # shellcheck disable=SC2046
    bad=$(round1_bad $(pinned_addrs "$pinned"))
    bad="$bad|unsigned request refused"
    out=$(ro "$sh" "$R_ANCHOR_WAIT" "$su" "$t_c" "$a0" "$wait" "$bad") && rc=0 || rc=$?
    case $rc in
      0) anchor=$(sed -n 's/^OK epoch=\([0-9]*\).*/\1/p' <<<"$out"); say "  ok    anchor $anchor signed after the restart" ;;
      3) if [ "$NET" = testnet ]; then
           warn "no anchor on testnet within $wait s of the restart (nothing it can anchor yet). The custodians answered round one; run ops/infra-rollout.sh 2a testnet --execute once the chain can anchor: 2e, 3 and later wait for it."
         else
         warn "no anchor on mainnet within $wait s of the restart (nothing to anchor?). Two shares answered round one; 2air waits for a real anchor before anything relies on the vault."
         fi ;;
      *) fail_phase "an upgraded custodian failed a real round on $NET: ${out#FAIL }" ;;
    esac
  fi
  ro "$(host_of "$SCAN")" "$R_SCAN_AGREES" "$(unit_of "$SCAN")" "$SCAN_PORT" 600 >/dev/null || [ "$DRY" = 1 ] || fail_phase "ZynScan stopped agreeing"
  rollback_plan
  state_record "$NET" 2 passed "pub=$COORD_PUB" "air=$([ -n "$AIR_ADDR" ] && echo pending || echo none)" "node_up=$t_c" "anchor=$anchor" "a0=$a0" \
    "node_sha=$(local_sha "$(bin_path "$sh" zyn-object-node)" | cut -c1-16)" "single_replica=$([ "$SINGLE_REPLICA" = 1 ] && echo yes || echo no)"
  [ "$CHAIN" != 26460 ] || warn "the mainnet custodians run with ZYN_CUSTODY_UNSAFE_BLIND_MAINNET for the observe week (an hourly alert says so); phase 2e takes it out"
  [ -z "$AIR_ADDR" ] || air_steps
  say "== phase 2 done on $NET"
}

air_steps() {
  cat <<EOF

== The Air (share 0$AIR_PIN, $AIR_ADDR on the coordinator): by hand, on the Air, now
   The vault runs on two shares until this is done. Nothing after phase 2 runs on
   mainnet until 2air has passed.
   1. Build on a Mac from this commit ($(git_commit)):
        cargo build --release -p zynzapd --bin zyn-custodian
      and copy target/release/zyn-custodian over the Air's ~/.zyn/bin/zyn-custodian
      (keep the old one as zyn-custodian.bak-$STAMP).
   2. chmod 600 <share dir>/share-*.bin <share dir>/public.bin <share dir>/$POLICY_FVK_FILE
   3. In the custodian's environment (its launchd plist or env file):
$( (echo "ZYN_CUSTODY_COORDINATORS=$COORD_PUB${EXTRA_COORDINATORS:+,$EXTRA_COORDINATORS}"; echo "ZYN_CUSTODY_CHAIN=$CHAIN"; policy_custodian_env "$POLICY_MODE_FIRST" "<share dir>" yes "$REPLICA_KEYS" "$REPLICA_QUORUM" "$FK" - - no) | grep -v '^-' | sed 's/^/        /')
      ZYN_CUSTODY_LEDGER_INIT=yes is for the first start only: remove it once it runs.
      Never set $POLICY_FORBIDDEN.
   4. Restart it: launchctl kickstart -k gui/\$(id -u)/dev.zyn.custodian
   5. Its log must say "share zcash <hex> serving on" and
      "answering only chain $CHAIN requests signed by coordinator $COORD_PUB".
   6. Then, here: ops/infra-rollout.sh 2air $NET --execute
      (round one from all three, then a real anchor in which none fails a round)
EOF
}

phase2a() {
  need_prior 2a
  local sh su l2 out rc since a0 bad pins ep=""
  [ "$NET" = testnet ] || die "2a is testnet's; on mainnet 2air proves the anchor"
  sh=$(host_of "$SEQ") su=$(unit_of "$SEQ")
  l2=$(state_last "$NET" 2)
  COORD_PUB=$(state_field "$l2" pub)
  ishex64 "$COORD_PUB" || prereq_fail "no coordinator key recorded by phase 2 on $NET"
  if [ "$(state_field "$l2" anchor)" != pending ]; then say "  ok    phase 2 already saw anchor $(state_field "$l2" anchor); nothing to prove"; return 0; fi
  since=$(numor "$(state_field "$l2" node_up)" 0) a0=$(numor "$(state_field "$l2" a0)" 0)
  seq_facts
  if [ "$DRY" = 1 ]; then
    say "  [dry-run] $sh: gate: an anchor past epoch $a0 signed since phase 2's restart (@$since), within $ANCHOR_WAIT_TESTNET s, with no upgraded custodian failing a round since then"
    return 0
  fi
  pins=$(kv env.ZYN_CUSTODIANS "$SEQ_INFO")
  # shellcheck disable=SC2046
  bad=$(round1_bad $(pinned_addrs "$pins"))
  bad="$bad|unsigned request refused"
  out=$(ro "$sh" "$R_ANCHOR_WAIT" "$su" "$since" "$a0" "$ANCHOR_WAIT_TESTNET" "$bad") && rc=0 || rc=$?
  case $rc in
    0) ep=$(sed -n 's/^OK epoch=\([0-9]*\).*/\1/p' <<<"$out"); say "  ok    anchor $ep signed since phase 2" ;;
    3) die "no anchor past epoch $a0 yet: run 2a again once the chain can anchor (nothing was changed)" ;;
    *) die "an upgraded custodian failed a real round since phase 2: ${out#FAIL } (nothing was changed)" ;;
  esac
  state_record "$NET" 2a passed "pub=$COORD_PUB" "anchor=$ep"
  say "== testnet's phase 2 is proven by anchor $ep"
}

phase2air() {
  need_prior 2air
  local sh su out rc t_c a0 bad pins ep=""
  sh=$(host_of "$SEQ") su=$(unit_of "$SEQ")
  [ -n "$AIR_ADDR" ] || die "$NET has no Air"
  COORD_PUB=$(state_field "$(state_last "$NET" 2)" pub)
  ishex64 "$COORD_PUB" || prereq_fail "no coordinator key recorded by phase 2 on $NET"
  seq_facts
  build "$sh" zyn-custody-check
  upload "$sh" "$(bin_path "$sh" zyn-custody-check)" "$STAGE/zyn-custody-check" || die "upload"
  if [ "$DRY" = 1 ]; then
    say "  [dry-run] $sh: gate: zyn-custody-check --all (round one only): every custodian, the Air at $AIR_ADDR@$AIR_PIN included"
    say "  [dry-run] $sh: gate: then a real anchor within $ANCHOR_WAIT_MAINNET s in which no custodian, the Air included, fails a round"
    return 0
  fi
  pins=$(kv env.ZYN_CUSTODIANS "$SEQ_INFO")
  case ",$pins," in *",$AIR_ADDR@$AIR_PIN,"*) ;; *) die "the node's ZYN_CUSTODIANS does not pin the Air as $AIR_ADDR@$AIR_PIN: run phase 2 again" ;; esac
  t_c=$(host_now "$sh") || die "cannot read the clock of $sh"
  a0=$(numor "$(anchored_epoch)" 0)
  custody_check --all || die "not every custodian answers round one; the Air is not done (nothing was changed)"
  # shellcheck disable=SC2046
  bad=$(round1_bad $(pinned_addrs "$pins" --all))
  bad="$bad|unsigned request refused"
  out=$(ro "$sh" "$R_ANCHOR_WAIT" "$su" "$t_c" "$a0" "$ANCHOR_WAIT_MAINNET" "$bad") && rc=0 || rc=$?
  case $rc in
    0) ep=$(sed -n 's/^OK epoch=\([0-9]*\).*/\1/p' <<<"$out"); say "  ok    anchor $ep signed with every custodian answering" ;;
    3) die "no anchor within $ANCHOR_WAIT_MAINNET s: run 2air again once the chain has something to anchor (nothing was changed)" ;;
    *) die "a custodian failed a real round: ${out#FAIL } (nothing was changed)" ;;
  esac
  state_record "$NET" 2air passed "pub=$COORD_PUB" "anchor=$ep"
  say "== all $CUSTODIAN_COUNT custodians answer on $NET, and anchor $ep signed"
}

# =============================================================== phase 2e
# observe_verdict <custodian-log output>: why the observe week does not count
# as clean, or nothing. What it cannot see (an unreadable, volatile or rotated
# journal, no start line old enough) is unknown, never clean. A custodian need
# not have co-signed: the coordinator always takes the lowest identifiers for
# round two (payout.rs), so one share answers round one only, and its policy
# reads every request there. That anchors were signed at all is checked on
# the coordinator.
observe_verdict() {
  local o=$1 now oldest
  [ "$(kv journal "$o")" = ok ] || { echo "unknown: its journal cannot be read"; return 0; }
  now=$(numor "$(kv now "$o")" 0)
  [ "$(numor "$(kv starts "$o")" 0)" -ge 1 ] || { echo "unknown: no start line since phase 2 in its journal (volatile or rotated, or it never started under the policy)"; return 0; }
  [ "$(kv starts "$o")" = "$(kv observe_starts "$o")" ] || { echo "it started $(kv enforce_starts "$o") time(s) under enforce and $(kv other_starts "$o") without a policy since phase 2"; return 0; }
  oldest=$(numor "$(kv oldest_start "$o")" "$now")
  [ $((now - oldest)) -ge $((ENFORCE_AFTER_DAYS * 86400)) ] || { echo "unknown: its journal shows $(( (now - oldest) / 86400 )) day(s) under observe, not $ENFORCE_AFTER_DAYS (volatile, rotated, or too soon)"; return 0; }
  [ "$(kv would "$o")" = 0 ] || { echo "$(kv would "$o") would-refuse line(s): $(kv would_line "$o")"; return 0; }
  [ "$(kv refused "$o")" = 0 ] || { echo "$(kv refused "$o") refusal(s): $(kv refused_line "$o")"; return 0; }
  [ "$(kv blind "$o")" = 0 ] || { echo "$(kv blind "$o") blind signing(s) outside this rollout's own checks: $(kv blind_line "$o")"; return 0; }
  return 0
}
# node_built_here: the sequencer's binary is one this rollout installed on this
# net (the node_sha phases 2, 3 and 5 record).
node_built_here() {
  local have
  have=$(kv sha "$SEQ_INFO" | cut -c1-16)
  [ -n "$have" ] && [ -f "$(state_file)" ] && grep " $NET \(2\|3\|5\) \(passed\|installed\) " "$(state_file)" | grep -q " node_sha=$have"
}
# custodian_id <host> <unit>: the share identifier its running start line names.
custodian_id() {
  local out
  out=$(ro "$1" "$R_LOG_WAIT" "$2" - 30 "$SHARE_RE" -) || return 1
  sed -n 's/.*share zcash \([0-9a-f]\{64\}\)[ ,].*/\1/p' <<<"$out" | head -1
}
# enforce_proof <entry> <host> <unit> <coordinator time> <custodian time> <after epoch> <secs> <restarted: 1|0>
# After a custodian went to enforce: a real anchor signed after the switch
# with it co-signing (its own "signed an anchor spend" line), refusing nothing
# and signing nothing blind. If the coordinator never picks it for round two,
# two real anchors after the switch in which it answered the spend round one
# (the request the policy reads; zyn-custody-check's round one is blind,
# which enforce refuses) prove it. No anchor in time: unproven, so it fails.
PROOF_WHY=""
enforce_proof() {
  local entry=$1 h=$2 u=$3 tc=$4 tx=$5 after=$6 wait=$7 restarted=$8 addr bad out rc ep anchors=0 epochs="" cl start=$SECONDS left
  addr=${entry%%@*}
  # shellcheck disable=SC2086
  bad=$(round1_bad "$addr" $proven_addrs)
  while [ $anchors -lt 3 ]; do
    left=$((wait - (SECONDS - start)))
    [ $left -gt 0 ] || break
    out=$(ro "$sh" "$R_ANCHOR_WAIT" "$su" "$tc" "$after" "$left" "$bad") && rc=0 || rc=$?
    case $rc in
      0) ;;
      3) break ;;
      *) PROOF_WHY="the coordinator logged: ${out#FAIL }"; return 1 ;;
    esac
    ep=$(sed -n 's/^OK epoch=\([0-9]*\).*/\1/p' <<<"$out")
    isnum "$ep" || { PROOF_WHY="the coordinator's anchor line has no epoch"; return 1; }
    anchors=$((anchors + 1)) after=$ep epochs="$epochs $ep"
    cl=$(ro "$h" "$R_CUSTODIAN_LOG" "$u" "$tx" "$tx" - "$POLICY_START" "$POLICY_SIGNED" "$POLICY_WOULD_REFUSE" "$POLICY_REFUSED" "$POLICY_BLIND") || cl="journal=error"
    [ "$(kv journal "$cl")" = ok ] || { PROOF_WHY="its journal cannot be read, so its part is unknown"; return 1; }
    if [ "$restarted" = 1 ]; then
      [ "$(numor "$(kv starts "$cl")" 0)" -ge 1 ] && [ "$(kv starts "$cl")" = "$(kv enforce_starts "$cl")" ] \
        || { PROOF_WHY="its log since the switch does not show it starting under enforce (and only so)"; return 1; }
    fi
    [ "$(kv refused "$cl")" = 0 ] || { PROOF_WHY="it refused under enforce: $(kv refused_line "$cl")"; return 1; }
    [ "$(kv blind "$cl")" = 0 ] || { PROOF_WHY="it signed a blind request: $(kv blind_line "$cl")"; return 1; }
    [ "$(kv would "$cl")" = 0 ] || { PROOF_WHY="it logged an observe-mode line under enforce: $(kv would_line "$cl")"; return 1; }
    if [ "$(numor "$(kv signed "$cl")" 0)" -ge 1 ]; then
      say "  ok    $h:$u co-signed anchor $ep under enforce"
      return 0
    fi
    say "  --    anchor $ep signed without $h:$u in round two (it answered round one); waiting for another"
  done
  if [ $anchors -ge 2 ]; then
    say "  ok    $h:$u answered the spend round one of anchors$epochs under enforce and refused nothing (the coordinator picked other shares for round two)"
    return 0
  fi
  PROOF_WHY="$anchors anchor(s) in $wait s after the switch: not proven to sign under enforce"
  return 1
}
# stop_2e <why>: a share the next switch relies on does not answer. Nothing is
# restored (the shares already on enforce were each proven; restarting them now
# would take one more away), and nothing more is switched.
stop_2e() {
  say "  FAIL  $*"
  [ "$DRY" = 1 ] && return 0
  state_record "$NET" 2e stopped "why=$(tr ' ' '_' <<<"$*" | cut -c1-120)"
  die "phase 2e stopped on $NET: $*. The custodians already on enforce stay there (each signed under it); nothing else changed."
}
phase2e() {
  need_prior 2e
  local e h u info sh su c changes dir wait facts l2 p2t since bs win out rc why thr pins id entry o n t_c t_x a0 proven="" proven_addrs="" restarted
  sh=$(host_of "$SEQ") su=$(unit_of "$SEQ")
  fence_keys
  replica_trust
  seq_facts
  l2=$(state_last "$NET" 2)
  COORD_PUB=$(state_field "$l2" pub)
  ishex64 "$COORD_PUB" || prereq_fail "no coordinator key recorded by phase 2 on $NET"
  # The observe week, from each custodian's own journal: from an hour before
  # phase 2 passed (its observe start) to now. Blind signings count from the
  # coordinator's restart onto spend ops (node_up), outside this rollout's own
  # round-one checks.
  if [ -n "$l2" ]; then p2t=$(state_epoch "$l2"); else p2t=$(date +%s); fi
  since=$((p2t - 3600))
  bs=$(( $(numor "$(state_field "$l2" node_up)" "$p2t") + 60 ))
  win=$(check_windows)
  say "== observe logs since phase 2 (each custodian's journal must reach back $ENFORCE_AFTER_DAYS days)"
  for e in $CUSTODIANS; do
    h=$(host_of "$e") u=$(unit_of "$e")
    out=$(ro "$h" "$R_CUSTODIAN_LOG" "$u" "$since" "$bs" "${win:--}" "$POLICY_START" "$POLICY_SIGNED" "$POLICY_WOULD_REFUSE" "$POLICY_REFUSED" "$POLICY_BLIND") || out="journal=error"
    why=$(observe_verdict "$out")
    check "$([ -z "$why" ] && echo 0 || echo 1)" "$e: ${why:-observe since $(( ($(numor "$(kv now "$out")" 0) - $(numor "$(kv oldest_start "$out")" 0)) / 86400 )) day(s), $(kv signed "$out") co-signed spend(s), no would-refuse, refusal or blind signing}"
  done
  out=$(ro "$sh" "$R_ANCHOR_WAIT" "$su" "$bs" 0 0 - unit) && rc=0 || rc=$?
  check "$([ $rc = 0 ] && echo 0 || echo 1)" "$SEQ: $( [ $rc = 0 ] && echo "anchors signed since phase 2 (first: epoch $(sed -n 's/^OK epoch=\([0-9]*\).*/\1/p' <<<"$out"))" || echo "unknown: no anchor signed since phase 2, so nothing was observed")"
  [ -z "$AIR_ADDR" ] || say "  --    the Air is not read from here: check its log by hand for would-refuse, refusal and blind-signing lines first"
  if [ $fails -gt 0 ]; then
    [ "$DRY" = 1 ] && say "  WOULD REFUSE: fix the node, not the policy (RUNBOOK 4v); an unknown log counts as not clean"
    [ "$DRY" = 1 ] || die "the observe week is not clean, or not known to be, on $NET: fix the node, not the policy (RUNBOOK 4v)"
  fi
  step "2e: the spend policy to enforce on $NET, one custodian at a time, each proven before the next"
  build "$sh" zyn-custody-check
  upload "$sh" "$(bin_path "$sh" zyn-custody-check)" "$STAGE/zyn-custody-check" || die "upload"
  if [ "$NET" = testnet ]; then wait=$ANCHOR_WAIT_TESTNET; else wait=$((ANCHOR_WAIT_MAINNET * 2)); fi
  thr=$(numor "$(kv env.ZYN_CUSTODY_THRESHOLD "$SEQ_INFO")" 2)
  pins=$(kv env.ZYN_CUSTODIANS "$SEQ_INFO")
  # The coordinator must run a build this rollout installed (phase 2 on): under
  # enforce the custodians refuse an exit payment without its ZYX memo, which
  # an older node never writes. And the same exit signers as the custodians get.
  if ! node_built_here; then
    prereq_fail "$SEQ runs sha256 $(kv sha "$SEQ_INFO" | cut -c1-16), no build this rollout installed on $NET: run phase 2 (or 3, 5) first"
  fi
  [ "$(kv env.ZYN_CUSTODY_EXIT_SIGNERS "$SEQ_INFO")" = "$POLICY_EXIT_SIGNERS" ] || [ "$DRY" = 1 ] \
    || prereq_fail "$SEQ runs ZYN_CUSTODY_EXIT_SIGNERS=$(kv env.ZYN_CUSTODY_EXIT_SIGNERS "$SEQ_INFO"), the custodians get $POLICY_EXIT_SIGNERS: every exit would be refused. Run phase 2 again"
  for e in $CUSTODIANS; do
    h=$(host_of "$e") u=$(unit_of "$e")
    # shellcheck disable=SC2086
    info=$(ro "$h" "$R_PROBE_UNIT" "$u" $CUSTODIAN_VARS) || fail_phase "cannot read $e"
    custodian_ready "$e" "$info" || fail_phase "$READY_WHY"
    dir=$(kv env.ZYN_CUSTODY_SHARE "$info")
    facts=$(ro "$h" "$R_CUSTODIAN_FILES" "$dir" "$(kv user "$info")") || fail_phase "cannot read $dir on $h"
    if ! grep -q '^ledger=present' <<<"$facts" || { [ -n "$TREASURY_FACTS" ] && [ "$(kv treasury_ledger "$TREASURY_FACTS")" != present ]; }; then
      fail_phase "$e has no outflow ledger (or no treasury ledger) at enforce time: run phase 2 again (observe makes it), or restore it from the backup. It is never made afresh here: an empty ledger forgets what was signed"
    fi
    if [ "$DRY" = 1 ]; then
      entry="<address-of-$u>@<identifier>"
      say "  [dry-run] $sh: gate: before $u restarts, at least $thr of the other shares answer (on enforce and proven here, or round one as this coordinator)"
    else
      id=$(custodian_id "$h" "$u") || fail_phase "$e does not say which share it is"
      ishex64 "$id" || fail_phase "$e does not say which share it is"
      entry=$(tr ',' '\n' <<<"$pins" | grep -E "@$id\$" | head -1)
      [ -n "$entry" ] || fail_phase "$e (share $id) is at no address of the coordinator's ZYN_CUSTODIANS"
      # Never fewer than the threshold: while this one restarts, the others sign.
      n=0
      for o in $(tr ',' ' ' <<<"$pins"); do
        [ "$o" = "$entry" ] && continue
        case " $proven " in
          *" $o "*) n=$((n + 1)); say "  ok    $o signs under enforce (proven above)" ;;
          *) if custody_check --all "$o" 1; then n=$((n + 1)); else say "  --    $o does not answer round one"; fi ;;
        esac
      done
      [ $n -ge "$thr" ] || stop_2e "only $n of the other shares answer: switching $e would leave fewer than $thr"
    fi
    t_c=$(host_now "$sh") || fail_phase "cannot read the clock of $sh"
    t_x=$(host_now "$h") || fail_phase "cannot read the clock of $h"
    a0=$(numor "$(anchored_epoch)" 0)
    changes=()
    while IFS= read -r c; do changes+=("$c"); done < <(custodian_changes enforce "$h" "$info" "$facts")
    APPLY_NOOP=0
    apply_unit "$h" "$u" - "spend policy enforce && $SHARE_RE" "$(custodian_bad)" 90 "${changes[@]}" \
      || fail_phase "$e did not start under enforce"
    restarted=1; [ "$APPLY_NOOP" = 1 ] && restarted=0
    if [ "$DRY" = 1 ]; then
      say "  [dry-run] $sh: gate: an anchor past epoch $a0 signs within $wait s of the switch, $u co-signing under enforce (or answering the spend round one of two), refusing nothing, signing nothing blind; no proven share fails a round"
    else
      enforce_proof "$entry" "$h" "$u" "$t_c" "$t_x" "$a0" "$wait" "$restarted" || fail_phase "$e is not proven to sign under enforce: $PROOF_WHY"
      if [ "$CHAIN" = 26460 ]; then
        # The observe week's override is gone, from the file and the process.
        # shellcheck disable=SC2086
        info=$(ro "$h" "$R_PROBE_UNIT" "$u" $CUSTODIAN_VARS) || fail_phase "cannot read $e"
        ! grep -q '^unsafe.ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=' <<<"$info" || fail_phase "$e still has ZYN_CUSTODY_UNSAFE_BLIND_MAINNET ($(grep '^unsafe.ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=' <<<"$info" | cut -d= -f2 | tr '\n' ' '))"
        say "  ok    $e runs without ZYN_CUSTODY_UNSAFE_BLIND_MAINNET (file and process)"
        mut "$h" "stop the observe-week alert for $u" "$R_BLIND_WATCH_OFF" "$u" || fail_phase "the observe-week alert for $u did not stop"
      fi
    fi
    proven="$proven $entry" proven_addrs="$proven_addrs ${entry%%@*}"
    # Proven under enforce: a later failure in this run leaves it there. Putting
    # it back would return it to observe (on 26460, to the blind override).
    [ "$DRY" = 1 ] || unapply "$h" "$u"
  done
  rollback_plan
  state_record "$NET" 2e passed
  [ -z "$AIR_ADDR" ] || say "== the Air: set ZYN_CUSTODY_POLICY=enforce there and restart it the same way (phase 2 steps 3-5), one share at a time"
  say "== phase 2e done on $NET"
}

# ================================================================ phase 3
phase3() {
  need_prior 3
  local sh su s fence t
  fence_keys
  seq_facts
  sh=$(host_of "$SEQ") su=$(unit_of "$SEQ")
  build "$sh" zyn-object-node
  build "$(host_of "$SCAN")" zynscan
  [[ $FENCE_LEASE =~ ^[0-9]+$ ]] && [ "$FENCE_LEASE" -le $MAX_LEASE_SECS ] || die "FENCE_LEASE=$FENCE_LEASE: the node refuses a lease over $MAX_LEASE_SECS s"
  step "3: fencing on $SEQ (term 0, lease $FENCE_LEASE s), then ZynScan"
  upload "$(host_of "$SCAN")" "$(bin_path "$(host_of "$SCAN")" zynscan)" "$STAGE/zynscan-preflight" || die "upload"
  mut "$(host_of "$SCAN")" "the new ZynScan replays the journal on 127.0.0.1:18093 and must agree first" "$R_SCAN_PREFLIGHT" "$STAGE/zynscan-preflight" "$(unit_of "$SCAN")" \
    || die "the new ZynScan does not agree with the node; nothing was changed"
  t=$(host_now "$sh") || fail_phase "cannot read the clock of $sh"
  APPLY_NOOP=0
  apply_unit "$sh" "$su" "$(bin_path "$sh" zyn-object-node)" "sealed epoch && fencing ON — term 0" "fencing OFF|HALT|halted|panicked" 300 \
    "ZYN_FENCE_KEYS=$FK" "ZYN_FENCE_LEASE_SECS=$FENCE_LEASE" || fail_phase "$SEQ did not come back fenced"
  [ "$APPLY_NOOP" = 0 ] || t=-   # nothing restarted: any sealing in the last 15 min
  if [ "$DRY" = 0 ]; then
    s=$(seq_health "$t") || fail_phase "$SEQ unhealthy after fencing: $(grep FAIL <<<"$s" | head -1)"
    fence=$(kv fence "$s")
    [ "$(kv term "$s")" = 0 ] || fail_phase "term is $(kv term "$s"), not 0"
    case "$FENCE_LEASE:$fence" in 0:held|0:lapsed|0:waiting) ;; *:held) ;; *) fail_phase "fence is $fence" ;; esac
    say "  ok    term 0, fence $fence"
  else
    say "  [dry-run] $sh: gate: zyn_status term 0 and fence held"
  fi
  apply_unit "$(host_of "$SCAN")" "$(unit_of "$SCAN")" "$(bin_path "$(host_of "$SCAN")" zynscan)" - - 60 || fail_phase "$SCAN did not come back"
  if [ "$DRY" = 0 ]; then
    ro "$(host_of "$SCAN")" "$R_SCAN_AGREES" "$(unit_of "$SCAN")" "$SCAN_PORT" 1200 || fail_phase "$SCAN does not agree"
  else
    say "  [dry-run] gate: $SCAN agrees: true within 20 min"
  fi
  rollback_plan
  state_record "$NET" 3 passed "fence_lease=$FENCE_LEASE" "node_sha=$(local_sha "$(bin_path "$sh" zyn-object-node)" | cut -c1-16)"
  say "== phase 3 done on $NET"
}

# =============================================================== phase 3b
# The off-box backup of what the DA mirror does not carry (operators stream,
# RUNBOOK 5h-ter). A standby without it rebuilds the vault note trees for
# about 11 days, so this runs before anyone relies on the standby.
IFS= read -r -d '' R_BACKUP_ENV_CHECK <<'REMOTE' || true
# zyn-rollout:backup-env-check
set -u
f=$1 chain=$2
[ -f "$f" ] || { echo "FAIL no $f"; exit 1; }
m=$(stat -c %a "$f"); [ "$m" = 600 ] || { echo "FAIL $f is mode $m, not 600"; exit 1; }
grep -q "<" "$f" && { echo "FAIL $f still holds a <placeholder>"; exit 1; }
grep -qx "ZYN_BACKUP_CHAIN=$chain" "$f" || { echo "FAIL $f is not for chain $chain"; exit 1; }
grep -q "^ZYN_BACKUP_TO=zynseal1:" "$f" || { echo "FAIL $f has no ZYN_BACKUP_TO=zynseal1:<offline public key>"; exit 1; }
k=$(sed -n "s/^ZYN_BACKUP_SIGN_KEY=//p" "$f" | tail -1)
[ -n "$k" ] || { echo "FAIL $f has no ZYN_BACKUP_SIGN_KEY (this box's signing key: zyn-seal signer-keygen <file>, mode 600)"; exit 1; }
[ -f "$k" ] || { echo "FAIL ZYN_BACKUP_SIGN_KEY $k does not exist"; exit 1; }
m=$(stat -c %a "$k"); [ "$m" = 600 ] || { echo "FAIL $k is mode $m, not 600"; exit 1; }
echo "OK $f"
REMOTE
IFS= read -r -d '' R_INSTALL_BACKUP <<'REMOTE' || true
# zyn-rollout:install-backup
set -eu
stage=$1 stamp=$2
for b in zyn-backup zyn-seal; do
  [ ! -e "/usr/local/bin/$b" ] || cp -p "/usr/local/bin/$b" "/usr/local/bin/$b.bak-$stamp"
  install -m 755 "$stage/$b" "/usr/local/bin/$b"
done
for u in zyn-backup@.service zyn-backup@.timer; do install -m 644 "$stage/$u" "/etc/systemd/system/$u"; done
systemctl daemon-reload
echo "OK backup installed"
REMOTE
IFS= read -r -d '' R_BACKUP_RUN <<'REMOTE' || true
# zyn-rollout:backup-run
set -u
c=$1
/usr/local/bin/zyn-backup --env "/etc/zyn/backup-$c.env" --dry-run || { echo "FAIL the dry run of zyn-backup failed"; exit 1; }
# Only this run's line counts, never an earlier backup's.
t=$(date +%s); sleep 1; t=$((t + 1))
systemctl start "zyn-backup@$c.service" || { journalctl -u "zyn-backup@$c.service" -n 15 --no-pager -o cat; echo "FAIL the first backup failed"; exit 1; }
line=$(journalctl -u "zyn-backup@$c.service" --since "@$t" --no-pager -o cat | grep -E "sealed, sent to .* as " | tail -1)
[ -n "$line" ] || { echo "FAIL zyn-backup did not say where it sent the backup"; exit 1; }
echo "SENT ${line##* as }" | cut -d" " -f1-2
k=$(sed -n "s/^ZYN_BACKUP_SIGN_KEY=//p" "/etc/zyn/backup-$c.env" | tail -1)
echo "SIGNER $(/usr/local/bin/zyn-seal signer-pubkey "$k" 2>/dev/null)"
systemctl enable --now "zyn-backup@$c.timer" >/dev/null && echo "OK timer zyn-backup@$c.timer"
REMOTE
IFS= read -r -d '' R_BACKUP_OFF <<'REMOTE' || true
# zyn-rollout:backup-off
systemctl disable --now "zyn-backup@$1.timer" 2>/dev/null || true
echo "backup timer off"
REMOTE
phase3b() {
  need_prior 3b
  local sh su f name tmp
  sh=$(host_of "$SEQ") su=$(unit_of "$SEQ")
  f=/etc/zyn/backup-$CHAIN.env
  if ! ro "$sh" "$R_BACKUP_ENV_CHECK" "$f" "$CHAIN"; then
    prereq_fail "on $sh, copy ops/backup/backup.env.example to $f (mode 600) and fill it: ZYN_BACKUP_TO is the PUBLIC half of an offline key (zyn-seal keygen on a machine that is not a server), ZYN_BACKUP_DEST somewhere off this box, ZYN_BACKUP_SIGN_KEY this box's signing key (zyn-seal signer-keygen <file> on it, mode 600)"
  fi
  build "$sh" zyn-seal
  step "3b: install zyn-backup on $sh, take one backup, and open it here with the offline key"
  upload "$sh" "$(bin_path "$sh" zyn-seal)" "$STAGE/zyn-seal" || die "upload"
  for name in zyn-backup zyn-backup@.service zyn-backup@.timer; do upload "$sh" "ops/backup/$name" "$STAGE/$name" || die "upload"; done
  mut "$sh" "install zyn-backup, zyn-seal and the hourly timer" "$R_INSTALL_BACKUP" "$STAGE" "$STAMP" || die "the install failed"
  if [ "$DRY" = 1 ]; then
    mut "$sh" "one backup now (dry run first), then the hourly timer" "$R_BACKUP_RUN" "$CHAIN"
    say "  [dry-run] here: zyn-restore stage --from <--backup-from>/<that backup> --identity <--backup-identity>: every file against its manifest"
    return 0
  fi
  local run signer
  run=$(rsh "$sh" "$R_BACKUP_RUN" "$CHAIN") || true
  printf '%s\n' "$run" >&2
  name=$(sed -n 's/^SENT //p' <<<"$run" | head -1)
  signer=$(sed -n 's/^SIGNER //p' <<<"$run" | head -1)
  # The name comes from the host and becomes part of a local path: only
  # zyn-backup's own shape is taken (zyn-backup-<chain>-<UTC %Y%m%dT%H%M%SZ>.zsl).
  if [ -n "$name" ] && ! [[ $name =~ ^zyn-backup-$CHAIN-[0-9]{8}T[0-9]{6}Z\.zsl$ ]]; then
    mut "$sh" "backup timer off" "$R_BACKUP_OFF" "$CHAIN"
    state_record "$NET" 3b restored "why=the_host_named_its_backup_out_of_shape"
    die "the host named its backup '$(printf '%s' "$name" | tr -cd 'A-Za-z0-9._/-' | cut -c1-80)', which is not zyn-backup's name for chain $CHAIN; nothing was fetched, the timer is off"
  fi
  [ -n "$name" ] || { mut "$sh" "backup timer off" "$R_BACKUP_OFF" "$CHAIN"; state_record "$NET" 3b restored; die "the first backup did not complete; the timer is off again"; }
  if [ -z "$BACKUP_FROM" ] || [ -z "$BACKUP_IDENTITY" ] || [ -z "$BACKUP_SIGNER" ]; then
    state_record "$NET" 3b installed "backup=$name"
    die "backup $name taken and the timer runs. The round trip is not proven yet: run this phase again with --backup-from <where $name went, as reached from here> --backup-identity <offline key file> --backup-signer <$sh's signing key: it says $(printf '%s' "$signer" | tr -cd '0-9a-f' | cut -c1-64); check it on $sh yourself with zyn-seal signer-pubkey>"
  fi
  [[ $BACKUP_SIGNER =~ ^[0-9a-f]{64}$ ]] || die "--backup-signer is 64 hex characters"
  [ "$(printf '%s' "$signer" | tr -cd '0-9a-f')" = "$BACKUP_SIGNER" ] || die "$sh signs its backups with $(printf '%s' "$signer" | tr -cd '0-9a-f' | cut -c1-64), not the --backup-signer you gave; nothing was fetched"
  [ -r "$BACKUP_IDENTITY" ] || die "cannot read $BACKUP_IDENTITY"
  "$ZYN_CARGO" build --release -p zynzapd --bin zyn-seal || die "the local build of zyn-seal failed"
  tmp=$(mktemp -d)
  if ZYN_SEAL=$PWD/target/release/zyn-seal bash ops/backup/zyn-restore stage --from "$BACKUP_FROM/$name" --signer "$BACKUP_SIGNER" --identity "$BACKUP_IDENTITY" --stage "$tmp/stage"; then
    ls "$tmp/stage/data/notes-$CHAIN-"*.tree >/dev/null 2>&1 || warn "the backup holds no vault note trees: a standby would rebuild them for days"
    rm -rf "$tmp"
    state_record "$NET" 3b passed "backup=$name"
    say "== phase 3b done on $NET: $name opens with the offline key and matches its manifest"
  else
    rm -rf "$tmp"
    state_record "$NET" 3b failed "backup=$name"
    die "$name did not open or did not match its manifest; the timer keeps running, fix the destination or the key"
  fi
}

# ================================================================ phase 4
IFS= read -r -d '' R_ALERTS_OFF <<'REMOTE' || true
# zyn-rollout:alerts-off
set -u
systemctl disable --now zyn-alertd zyn-watchdog zyn-watch-tunnel 2>/dev/null || true
for u in $(systemctl list-units --all --no-legend --plain "zyn-alert-tail@*" | awk '{print $1}'); do systemctl disable --now "$u" || true; done
rm -f /etc/systemd/system/zyn-*.service.d/alerts.conf
systemctl daemon-reload
echo "alerts off; the units' alert drop-ins are removed (they never took effect without a restart)"
REMOTE
phase4() {
  need_prior 4
  local h=$ALERT_HOST triple bindir l code
  triple=$(host_triple "$h")
  bindir=target/$triple/release
  # The confirmation: the code from the last test alert, as read on the phone.
  # Only its sha256 is kept here; the code itself went out only in the alert.
  if [ -n "$ALERT_CODE" ]; then
    l=$(state_last "$NET" 4)
    [ "$(awk '{print $4}' <<<"$l")" = passed ] && [ -n "$(state_field "$l" code_sha)" ] || die "no test alert is waiting for its code on $NET: run phase 4 first"
    [ "$(printf '%s' "$ALERT_CODE" | shasum -a 256 | cut -c1-16)" = "$(state_field "$l" code_sha)" ] || die "that is not the code the test alert from $h carried"
    state_record "$NET" 4 passed "host=$h" delivered=yes
    say "== alerts on $NET reach you (the test alert's code came back)"
    return 0
  fi
  bash ops/alerts-setup.sh selftest || die "ops/alerts-setup.sh selftest failed"
  build "$h" zyn-alertd zyn-watchdog zyn-alertctl
  step "4: alerts on $h (ops/alerts-setup.sh)"
  if [ "$DRY" = 1 ]; then
    say "  [dry-run] local: ops/alerts-setup.sh install $h $bindir"
    say "  [dry-run] local: ops/alerts-setup.sh start $h   (refuses while a <PUT ... HERE> placeholder is left on $h)"
    say "  [dry-run] local: ops/alerts-setup.sh test $h <code>; ops/alerts-setup.sh verify $h"
    say "  [dry-run] if verify fails: $h: alerts-off (stop the relay and watchers, remove the alert drop-ins)"
    say "  [dry-run] then you confirm the code the test alert carried: ops/infra-rollout.sh 4 $NET --execute --alert-code <code>"
    return 0
  fi
  bash ops/alerts-setup.sh install "$h" "$bindir" || die "alerts-setup install failed on $h (it changes nothing before its checks pass)"
  if ! bash ops/alerts-setup.sh start "$h"; then
    state_record "$NET" 4 waiting "why=placeholders_or_tunnel_key"
    die "alerts are installed on $h but not started: fill the <PUT ... HERE> placeholders and the tunnel key there (RUNBOOK: Alerts), then run phase 4 again"
  fi
  code=$(od -An -N5 -tx1 /dev/urandom | tr -d ' \n')
  [[ $code =~ ^[0-9a-f]{10}$ ]] || die "cannot make a test code"
  if ! bash ops/alerts-setup.sh test "$h" "$code" >/dev/null || ! bash ops/alerts-setup.sh verify "$h"; then
    mut "$h" "alerts off" "$R_ALERTS_OFF"
    state_record "$NET" 4 restored
    die "the alerts on $h did not verify; they were switched off again"
  fi
  state_record "$NET" 4 passed "host=$h" delivered=pending "code_sha=$(printf '%s' "$code" | shasum -a 256 | cut -c1-16)"
  say "== phase 4 done: a test alert carrying a code went out from $h. When it reaches your phone:"
  say "   ops/infra-rollout.sh 4 $NET --execute --alert-code <the code in the alert>"
  say "   (mainnet phase 2 needs that confirmed on both nets.) Restart the zyn-* units on $h at a time of your choosing so their alert drop-ins apply"
}

# ================================================================ phase 5
# The gated rules' constants, per net (zyn-activation-scan consts prints all
# of them). Every one the build carries is checked; a name not on this list
# stops phase 5 until this script knows how to check it.
GATE_CONSTS="HARDENING_FROM EXIT_RULES_FROM OUTPUT_REFS_FROM WITNESS_FROM TYPED_FROM"
U64_MAX=18446744073709551615
pkeyf() { sed -n "s/^$2=//p" "$1" | tail -1; }   # <proposal file> <key>
pkey() { pkeyf "$PROPOSAL" "$1"; }
# proposal_why <file> <net>: why the file is not a usable proposal for that net, or nothing.
proposal_why() {
  local f=$1 n=$2 P c k E
  P=$(NET_PREFIX "$n") c=$(chain_of "$n")
  [ "$(pkeyf "$f" format)" = 1 ] || { echo "$f is not a format 1 proposal"; return 0; }
  [ "$(pkeyf "$f" chain)" = "$c" ] || { echo "$f is for chain $(pkeyf "$f" chain), not $c"; return 0; }
  E=$(pkeyf "$f" "${P}_HARDENING_FROM")
  isnum "$E" || { echo "$f has no ${P}_HARDENING_FROM"; return 0; }
  [ "$(pkeyf "$f" "${P}_EXIT_RULES_FROM")" = "$E" ] || { echo "$f: the exit rules epoch differs from the hardening epoch"; return 0; }
  isnum "$(pkeyf "$f" "${P}_WITNESS_FROM")" || { echo "$f: ${P}_WITNESS_FROM is not a number"; return 0; }
  for k in OUTPUT_REFS_FROM TYPED_FROM; do
    [ -z "$(pkeyf "$f" "${P}_$k")" ] || isnum "$(pkeyf "$f" "${P}_$k")" || { echo "$f: ${P}_$k is not a number"; return 0; }
  done
  for k in $(grep -oE '^(MAINNET|TESTNET)_[A-Z_]+_FROM=' "$f" | tr -d '=' | sort -u); do
    case " $GATE_CONSTS " in *" ${k#*_} "*) ;; *) echo "$f names $k, a constant this script does not know"; return 0 ;; esac
    case $k in "${P}"_*) ;; *) echo "$f (chain $c) names $k, the other net's constant"; return 0 ;; esac
  done
}
# consts_why <net prefix> <proposal file or -> <consts>: each of that net's
# gate constants in the build is the proposal's, or u64::MAX where the
# proposal does not name it. The witness epoch may also be the hardening epoch
# (the proposal's own documented switch). Prints why not, or nothing.
consts_why() {
  local P=$1 f=$2 consts=$3 k v pv
  for k in $GATE_CONSTS; do
    v=$(kv "${P}_$k" "$consts")
    isnum "$v" || { echo "the build reports no number for ${P}_$k"; return 0; }
    if [ "$f" = - ]; then pv=""; else pv=$(pkeyf "$f" "${P}_$k"); fi
    if [ -z "$pv" ]; then
      [ "$v" = "$U64_MAX" ] || { echo "the build sets ${P}_$k=$v, which no proposal names: it must stay $U64_MAX"; return 0; }
    elif [ "$k" = WITNESS_FROM ]; then
      [ "$v" = "$pv" ] || [ "$v" = "$(pkeyf "$f" "${P}_HARDENING_FROM")" ] || { echo "the build has ${P}_WITNESS_FROM=$v: it must stay $pv (off) or be $(pkeyf "$f" "${P}_HARDENING_FROM")"; return 0; }
    else
      [ "$v" = "$pv" ] || { echo "the build has ${P}_$k=$v, the proposal $pv: set the constant, rebuild, commit"; return 0; }
    fi
  done
}
# refs_check <height> <lead>: the Zcash tip and the bridge cursor, read live
# on the sequencer host; the height must be above both (lead 1: and at least
# MIN_LEAD_HOURS above the tip at 25 s blocks). Anything unread refuses.
# Prints "OK <what it read>", or why not.
refs_check() {
  local H=$1 lead=$2 facts tip cur
  facts=$(ro "$sh" "$R_ZCASH_FACTS" "$ZEBRA_PORT" "$SEQ_DATA" "$CHAIN" || true)
  tip=$(kv zcash_tip "$facts") cur=$(kv bridge_cursor "$facts")
  isnum "$tip" || { echo "cannot read the Zcash tip on $sh (Zebra on $ZEBRA_PORT)"; return 0; }
  [ "$cur" != absent ] || { echo "the node has no bridge cursor ($SEQ_DATA/chain-$CHAIN.bridge): ${P}_OUTPUT_REFS_FROM cannot be checked against it"; return 0; }
  isnum "$cur" || { echo "cannot read the bridge cursor on $sh"; return 0; }
  [ "$H" -gt "$cur" ] || { echo "the bridge cursor $cur is at or past ${P}_OUTPUT_REFS_FROM=$H: deposits already credited would be referenced again"; return 0; }
  [ "$H" -gt "$tip" ] || { echo "the Zcash tip $tip is at or past ${P}_OUTPUT_REFS_FROM=$H"; return 0; }
  if [ "$lead" = 1 ] && [ $(( (H - tip) * 25 )) -lt $((MIN_LEAD_HOURS * 3600)) ]; then echo "Zcash height $H is under $MIN_LEAD_HOURS h away (tip $tip)"; return 0; fi
  echo "OK tip $tip, bridge cursor $cur"
}
phase5() {
  need_prior 5
  local P O E H commit consts k v why s now left e h u sh su other t rec hold
  P=$(NET_PREFIX "$NET")
  if [ "$NET" = testnet ]; then O=MAINNET; else O=TESTNET; fi
  PROPOSAL=${PROPOSAL:-$STATE_DIR/proposal-$NET.txt}
  [ -f "$PROPOSAL" ] || die "no proposal $PROPOSAL: run ops/infra-activation-scan.sh $NET first"
  why=$(proposal_why "$PROPOSAL" "$NET"); [ -z "$why" ] || die "$why"
  E=$(pkey "${P}_HARDENING_FROM")
  # A partial scan (history skipped, or it did not reach the node's epoch)
  # concludes nothing: no flag lets it through.
  [ "$(pkey verdict)" != partial ] || die "the proposal's verdict is partial: the scan did not cover the whole history. Scan again from genesis on the node's own journal (ops/infra-activation-scan.sh $NET --execute)"
  [ "$(pkey probe_from)" = 0 ] || die "the proposal says probe_from=$(pkey probe_from): only a scan that probed from genesis (probe_from=0) can be installed; scan again without --probe-from"
  case $(pkey verdict) in clean|review) ;; *) die "the proposal's verdict is '$(pkey verdict)', not clean or review" ;; esac
  if [ "$(pkey verdict)" != clean ] && [ $REVIEWED = 0 ]; then
    die "the proposal's verdict is $(pkey verdict): read its findings (ops/infra-activation-scan.sh printed them), then pass --findings-reviewed"
  fi
  # The other net's constants ride in the same build (one activation commit).
  # On testnet they must be mainnet's proposal, or u64::MAX without one; on
  # mainnet, exactly what testnet was activated and confirmed with.
  other=-
  if [ "$NET" = testnet ] && [ -f "$STATE_DIR/proposal-mainnet.txt" ]; then
    other=$STATE_DIR/proposal-mainnet.txt
    why=$(proposal_why "$other" mainnet); [ -z "$why" ] || die "$why (remove it, or scan mainnet again)"
  fi
  seq_facts
  sh=$(host_of "$SEQ") su=$(unit_of "$SEQ")
  build "$sh" zyn-object-node zyn-activation-scan
  build "$(host_of "$SCAN")" zynscan
  for e in $REPLICAS; do build "$(host_of "$e")" zyn-object-replica; done
  step "5: the activation build on $NET (epoch $E): followers first, the sequencer last"
  upload "$sh" "$(bin_path "$sh" zyn-activation-scan)" "$STAGE/zyn-activation-scan" || die "upload"
  if [ "$DRY" = 1 ]; then
    say "  [dry-run] $sh: gate: every ${P}_* gate constant in the uploaded build is the proposal's (u64::MAX where it names none): $(for k in $GATE_CONSTS; do v=$(pkey "${P}_$k"); printf '%s=%s ' "$k" "${v:-MAX}"; done)"
    say "  [dry-run] $sh: gate: every ${O}_* constant is $( [ "$NET" = testnet ] && { [ "$other" = - ] && echo u64::MAX || echo "mainnet's proposal"; } || echo "what testnet was activated with")"
    consts=""
    for k in $GATE_CONSTS; do v=$(pkey "${P}_$k"); consts="$consts${P}_$k=${v:-$U64_MAX}
"; done
  else
    consts=$(ro "$sh" "$R_CONSTS" "$STAGE/zyn-activation-scan") || die "cannot read the build's constants"
    for k in $(grep -oE '^[A-Z][A-Z0-9_]*=' <<<"$consts" | tr -d '='); do
      case $k in MAINNET_*|TESTNET_*) ;; *) die "the build reports $k, which this script does not know how to check" ;; esac
      case " $GATE_CONSTS " in *" ${k#*_} "*) ;; *) die "the build reports $k, a constant this script does not check: add it to GATE_CONSTS and to the proposal first" ;; esac
    done
    why=$(consts_why "$P" "$PROPOSAL" "$consts"); [ -z "$why" ] || die "$why"
    if [ "$NET" = mainnet ]; then
      for k in $GATE_CONSTS; do
        v=$(state_field "$(state_last testnet 5)" "TESTNET_$k")
        isnum "$v" || die "testnet's phase 5 record has no TESTNET_$k"
        [ "$(kv "TESTNET_$k" "$consts")" = "$v" ] || die "this build's TESTNET_$k is $(kv "TESTNET_$k" "$consts"), testnet runs $v: the mainnet build must not change testnet's rules"
      done
    else
      why=$(consts_why "$O" "$other" "$consts"); [ -z "$why" ] || die "$why"
    fi
    v=""
    for k in $GATE_CONSTS; do [ "$(kv "${P}_$k" "$consts")" = "$U64_MAX" ] || v=1; done
    [ -n "$v" ] || die "every ${P}_* constant is still u64::MAX: nothing to activate"
  fi
  # Never too near: every follower must be on the build long before the epoch.
  s=$(seq_health || true)
  now=$(kv epoch "$s")
  if [[ $now =~ ^[0-9]+$ ]]; then
    [[ $(pkey assumed_epoch_secs) =~ ^[0-9]+$ ]] || die "$PROPOSAL has no assumed_epoch_secs"
    left=$(( (E - now) * $(pkey assumed_epoch_secs) ))
    [ "$E" -gt "$now" ] && [ $left -ge $((MIN_LEAD_HOURS * 3600)) ] \
      || prereq_fail "epoch $E is $((left / 3600)) h away at the fastest epoch (now $now): under $MIN_LEAD_HOURS h. Scan again for a later epoch"
    say "  ok    epoch $E is at least $((left / 3600)) h away (now $now)"
  else
    prereq_fail "cannot read the node's epoch"
  fi
  # Stable deposit references: a Zcash height above the bridge cursor and the
  # tip, read live here and again just before the sequencer takes the build.
  # A follower cannot catch a wrong height (an ingress rule), so this is the guard.
  H=$(kv "${P}_OUTPUT_REFS_FROM" "$consts")
  if [ "$H" != "$U64_MAX" ]; then
    isnum "$H" || die "no ${P}_OUTPUT_REFS_FROM to check"
    why=$(refs_check "$H" 1)
    case $why in "OK "*) say "  ok    Zcash height $H is above the live ${why#OK }" ;; *) prereq_fail "$why" ;; esac
  fi
  # The activation hold, before any follower takes the build: with the
  # proposal in its data directory, a sequencer whose build lacks the
  # proposal's constants (this old one, or a wrong one) seals nothing from
  # epoch E-1 on. It comes out once the new sequencer is up, or with a restore.
  hold=$SEQ_DATA/activation-proposal-$CHAIN.txt
  ispath "$hold" || die "the sequencer's data directory is not a plain absolute path"
  mut "$sh" "put the activation hold $hold (the proposal; the old sequencer stops at epoch $((E - 1)))" "$R_PUT_FILE" "$hold" "$(local_sha "$PROPOSAL")" 644 "$(base64 < "$PROPOSAL" | tr -d '\n')" \
    || die "could not put the activation hold on $sh; nothing was changed"
  PHASE_CLEANUP="$sh|$hold"
  for e in $REPLICAS; do
    h=$(host_of "$e") u=$(unit_of "$e")
    t=$(host_now "$h") || fail_phase "cannot read the clock of $h"
    APPLY_NOOP=0
    apply_unit "$h" "$u" "$(bin_path "$h" zyn-object-replica)" "following sequencer handoffs" "DISAGREES" 120 || fail_phase "$e did not come back"
    [ "$APPLY_NOOP" = 0 ] || t=-   # nothing restarted: read the unit's whole run
    [ "$DRY" = 1 ] || ro "$h" "$R_REPLICA_GATE" "$u" "$(anchored_epoch)" 5400 "$t" || fail_phase "$e does not verify after its restart"
  done
  upload "$(host_of "$SCAN")" "$(bin_path "$(host_of "$SCAN")" zynscan)" "$STAGE/zynscan-preflight" || die "upload"
  mut "$(host_of "$SCAN")" "the new ZynScan replays the journal from genesis on a spare port and must agree" "$R_SCAN_PREFLIGHT" "$STAGE/zynscan-preflight" "$(unit_of "$SCAN")" \
    || fail_phase "the activation build's ZynScan does not agree with the history"
  apply_unit "$(host_of "$SCAN")" "$(unit_of "$SCAN")" "$(bin_path "$(host_of "$SCAN")" zynscan)" - - 60 || fail_phase "$SCAN did not come back"
  [ "$DRY" = 1 ] || ro "$(host_of "$SCAN")" "$R_SCAN_AGREES" "$(unit_of "$SCAN")" "$SCAN_PORT" 1200 || fail_phase "$SCAN does not agree"
  if [ "$H" != "$U64_MAX" ] && [ "$DRY" = 0 ]; then
    why=$(refs_check "$H" 0)
    case $why in "OK "*) say "  ok    still above the live ${why#OK }" ;; *) fail_phase "just before the sequencer: $why" ;; esac
  fi
  t=$(host_now "$sh") || fail_phase "cannot read the clock of $sh"
  APPLY_NOOP=0
  apply_unit "$sh" "$su" "$(bin_path "$sh" zyn-object-node)" "sealed epoch" "HALT|halted|panicked" 300 || fail_phase "$SEQ did not come back"
  [ "$APPLY_NOOP" = 0 ] || t=-   # nothing restarted: any sealing in the last 15 min
  [ "$DRY" = 1 ] || seq_health "$t" >/dev/null || fail_phase "$SEQ unhealthy on the activation build"
  mut "$sh" "take the activation hold out (the new sequencer is up)" "$R_RM_FILE" "$hold" || warn "the activation hold $hold is still on $sh: the new build ignores it, but remove it by hand"
  PHASE_CLEANUP=""
  rollback_plan
  rec="epoch=$E node_sha=$(local_sha "$(bin_path "$sh" zyn-object-node)" | cut -c1-16)"
  for k in $GATE_CONSTS; do rec="$rec ${P}_$k=$(kv "${P}_$k" "$consts")"; done
  state_record "$NET" 5 installed "$rec"
  say "== phase 5 installed on $NET. When epoch $E has passed: ops/infra-rollout.sh 5c $NET --execute"
}

phase5c() {
  need_prior 5c
  local E s now a
  E=$(state_field "$(state_last "$NET" 5)" epoch)
  [[ $E =~ ^[0-9]+$ ]] || prereq_fail "no installed activation epoch recorded for $NET"
  seq_facts
  s=$(seq_health) || { [ "$DRY" = 1 ] || fail_confirm "$SEQ is unhealthy: $(grep FAIL <<<"$s" | head -1)"; }
  now=$(kv epoch "$s") a=$(kv anchored_epoch "$s")
  if [ "$DRY" = 0 ]; then
    [ "${now:-0}" -gt "$((E + 10))" ] || { say "not yet: epoch ${now:-?}, activation $E"; exit 3; }
    [ "${a:-0}" -ge "$E" ] || { say "not yet: anchored through ${a:-?}, wait for an anchor past $E"; exit 3; }
  fi
  ro "$(host_of "$SCAN")" "$R_SCAN_AGREES" "$(unit_of "$SCAN")" "$SCAN_PORT" 600 || [ "$DRY" = 1 ] || fail_confirm "$SCAN does not agree past the activation"
  for e in $REPLICAS; do
    [ "$DRY" = 1 ] && { say "  [dry-run] gate: $e verified through an anchor past epoch $E"; continue; }
    ro "$(host_of "$e")" "$R_REPLICA_GATE" "$(unit_of "$e")" "$a" 5400 || fail_confirm "$e does not verify past the activation"
  done
  state_record "$NET" 5c passed "epoch=$E"
  say "== the activation holds on $NET past epoch $E"
}
fail_confirm() {
  state_record "$NET" 5c failed "why=$(tr ' ' '_' <<<"$*" | cut -c1-120)"
  die "$*. The rules are live: do NOT roll the binaries back past the activation epoch (old binaries would disagree). Read RUNBOOK and docs/ROLLOUT-INFRA.md 'Phase 5 went wrong'."
}

case $phase in
  0) phase0 ;; 1) phase1 ;; 2) phase2 ;; 2a) phase2a ;; 2air) phase2air ;; 2e) phase2e ;;
  3) phase3 ;; 3b) phase3b ;; 4) phase4 ;; 5) phase5 ;; 5c) phase5c ;;
esac
if [ "$DRY" = 0 ]; then
  for e in $SEQ $SCAN $MIRRORS $REPLICAS $CUSTODIANS; do
    rsh "$(host_of "$e")" "$R_CLEAN_STAGE" "$STAGE" >/dev/null 2>&1 || true
  done
fi
