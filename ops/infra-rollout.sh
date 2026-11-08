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
#   2air           mainnet, after the Air was done by hand: all three answer round one
#   2e  enforce    the spend policy to enforce, after ENFORCE_AFTER_DAYS of clean observe
#   3  sequencer   fencing on the node (term 0, no ZYN_FENCE_TERM pin), then ZynScan
#   3b backup      zyn-backup on the sequencer host (hourly, sealed to an offline
#                  key, off the box); passes once one backup opens here and
#                  matches its manifest (--backup-from, --backup-identity)
#   4  alerts      ops/alerts-setup.sh for this net's host
#   5  activate    the consensus build (constants from the activation scan's
#                  proposal): every follower first, the sequencer last
#   5c confirm     after the activation epoch: ZynScan and the replicas still agree
#
# Gates follow every step; a failed gate puts that phase back (reverse order).
# Testnet first, always: a mainnet phase needs the same phase passed on testnet
# with the same commit (phase 5: testnet's 5c), recorded in $STATE_DIR/state.log.
#
# Options:
#   --execute              make the changes (asks before each step unless --yes)
#   --yes                  answer yes to every step question (YES=1 does the same)
#   --proposal <file>      phase 5: the activation proposal (default $STATE_DIR/proposal-<net>.txt)
#   --findings-reviewed    phase 5: the proposal's verdict is "review" and you read it
#   --backup-from <loc>    phase 3b: where backups land, as reached from here (a directory,
#                          rclone:<remote>:<path> or scp:<user>@<host>:<path>)
#   --backup-identity <f>  phase 3b: the offline key file (zyn-seal keygen) that opens them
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
POLICY_FILES="outflow.jsonl outflow.created approvals fence treasury.jsonl treasury.created treasury.registered"
# Never set by this script, refused wherever found (env-stage refuses them too):
POLICY_FORBIDDEN="ZYN_CUSTODY_UNSAFE_BLIND_MAINNET ZYN_CUSTODY_UNSAFE_BLIND_TREASURY_MAINNET ZYN_CUSTODY_UNSAFE_BLIND_SOL_BTC_MAINNET"
# Log lines (custodian) that stop phase 2e: observe mode found something it would refuse.
POLICY_WOULD_REFUSE='zyn-custodian: observe mode .* would refuse'
POLICY_REFUSED='zyn-custodian: refused (an exit spend|an anchor spend|a spend|spend round|a blind request|a treasury|treasury round|:)'

# policy_custodian_env <mode> <share dir> <init ledger: yes|no> <replica keys> <quorum>
#   <fence keys> <zebra host:port or -> <own replica's attestation file or -> <treasury: yes|no>
# One change per line; "-KEY" unsets.
policy_custodian_env() {
  echo "ZYN_CUSTODY_POLICY=$1"
  echo "ZYN_CUSTODY_VAULT_FVK=$2/$POLICY_FVK_FILE"
  echo "ZYN_CUSTODY_MAX_TX_ZAT=$POLICY_MAX_TX_ZAT"
  echo "ZYN_CUSTODY_MAX_DAY_ZAT=$POLICY_MAX_DAY_ZAT"
  echo "ZYN_CUSTODY_MAX_FEE_DAY_ZAT=$POLICY_MAX_FEE_DAY_ZAT"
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
  if [ "$3" = yes ]; then echo "ZYN_CUSTODY_LEDGER_INIT=yes"; else echo "-ZYN_CUSTODY_LEDGER_INIT"; fi
}
# policy_node_env <replica keys> <quorum>: the coordinator's side.
policy_node_env() {
  echo "ZYN_CUSTODY_SPEND_OPS=$NODE_SPEND_OPS"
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

MIN_FREE_KB=$((5 * 1024 * 1024))   # 5 GB on every host
MAX_SKEW_SECS=30                   # custodians refuse requests 300 s off their clock
PREFLIGHT_MAX_AGE=$((12 * 3600))   # a phase needs a preflight of this commit, this recent
MIN_LEAD_HOURS=12                  # phase 5 refuses an activation nearer than this
ANCHOR_WAIT_TESTNET=1800 ANCHOR_WAIT_MAINNET=3600

phase=${1:-}
case $phase in status) ;; *) net=${2:-} ;; esac
shift $(( $# < 2 ? $# : 2 ))
DRY=1 YES=${YES:-0} PROPOSAL="" REVIEWED=0 BACKUP_FROM="" BACKUP_IDENTITY=""
while [ $# -gt 0 ]; do
  case $1 in
    --execute) DRY=0 ;;
    --yes) YES=1 ;;
    --proposal) PROPOSAL=${2:?}; shift ;;
    --findings-reviewed) REVIEWED=1 ;;
    --backup-from) BACKUP_FROM=${2:?}; shift ;;
    --backup-identity) BACKUP_IDENTITY=${2:?}; shift ;;
    *) die "unknown option $1" ;;
  esac
  shift
done

if [ "$phase" = status ]; then
  [ -f "$(state_file)" ] && cat "$(state_file)" || say "nothing recorded in $(state_file)"
  exit 0
fi
case $phase in 0|1|2|2air|2e|3|3b|4|5|5c) ;; *) sed -n '2,45p' "$0"; exit 2 ;; esac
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
  case $p in 1) prev=0 ;; 2) prev=1 ;; 2air|2e) prev=2 ;; 3) prev=2 ;; 3b) prev=3 ;; 4) prev=3 ;; 5) prev=3 ;; 5c) prev=5 ;; *) prev="" ;; esac
  if [ -n "$prev" ]; then
    if [ "$prev" = 5 ]; then
      l=$(state_last "$NET" 5)
      [ "$(awk '{print $4}' <<<"$l")" = installed ] || prereq_fail "phase 5 is not installed on $NET"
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
  if [ "$NET" = mainnet ] && [ "$p" != 0 ] && [ "$p" != 2air ]; then
    if [ "$p" = 5 ]; then
      state_passed testnet 5c || prereq_fail "testnet has not passed phase 5c (activation confirmed): testnet first"
    elif ! state_passed testnet "$p" "$commit"; then
      prereq_fail "testnet has not passed phase $p with commit $commit: testnet first, with this build"
    fi
  fi
}

# ------------------------------------------------- apply and restore
APPLIED=()       # host|unit|stamp|mode|bin|envfile, in the order applied
GATE_LINES=""    # GATE lines of the last apply_unit
R_APPLY_POLL='# zyn-rollout:apply-poll
f=$1
if [ -f "$f.rc" ]; then echo "RC $(cat "$f.rc")"; cat "$f.log"; rm -f "$f" "$f.rc" "$f.log"; else echo WAIT; fi'

# apply_unit <host> <unit> <local bin or -> <gate> <bad> <secs> [change ...]
apply_unit() {
  local host=$1 unit=$2 src=$3 gate=$4 bad=$5 secs=$6
  shift 6
  local info bin have want="-" staged="-" envfile="-" envnew="-" wantenv="-" out c rc mode script i
  info=$(ro "$host" "$R_PROBE_UNIT" "$unit") || { say "  FAIL  $host: cannot read $unit"; return 1; }
  [ "$(kv exists "$info")" = yes ] || { say "  FAIL  $host has no unit $unit"; return 1; }
  bin=$(kv bin "$info") have=$(kv sha "$info")
  [ "$src" = - ] || want=$(local_sha "$src")
  if [ $# -gt 0 ]; then
    envfile=$(kv envfiles "$info")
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
    wantenv=""
    for c in "$@"; do case $c in -*) ;; *) wantenv="${wantenv:+$wantenv,}$c" ;; esac; done
    [ -n "$wantenv" ] || wantenv=-
  fi
  local binarg=$bin
  if [ "$src" = - ] || [ "$have" = "$want" ]; then binarg=-; fi
  if [ "$binarg" = - ] && [ "$envfile" = - ]; then
    if [ "$(kv active "$info")" = active ]; then
      say "  ok    $host: $unit already runs this build with this env; checking it"
      GATE_LINES=""
      if [ "$gate" != - ]; then
        local rest=$gate re
        while [ -n "$rest" ]; do
          re=${rest%% && *}
          if [ "$re" = "$rest" ]; then rest=""; else rest=${rest#* && }; fi
          out=$(ro "$host" "$R_LOG_WAIT" "$unit" 30 "$re" "$bad") || { say "  FAIL  $host: $unit: $out"; return 1; }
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
  script=/root/.zyn-rollout-apply-$unit-$STAMP.sh
  local starter
  starter="# zyn-rollout:apply-start
cat > $script <<'ZYNAPPLY'
$R_APPLY
ZYNAPPLY
chmod 700 $script
setsid nohup bash -c 'bash \"\$0\" \"\$@\"; echo \$? > \"\$0.rc\"' $script $(qargs "$unit" "$STAMP" "$binarg" "$staged" "$want" "$envfile" "$envnew" "$gate" "$bad" "$secs" "$wantenv") > $script.log 2>&1 < /dev/null &"
  rsh "$host" "$starter" || { say "  FAIL  could not start the apply on $host"; return 1; }
  out=""
  for i in $(seq 1 $(( (secs + 180) / 5 ))); do
    sleep "${POLL_SECS:-5}"
    out=$(rsh "$host" "$R_APPLY_POLL" "$script" || true)
    [ "$(head -1 <<<"$out")" = WAIT ] || [ -z "$out" ] || break
  done
  printf '%s\n' "$out" | sed '1d; s/^/   [remote] /'
  rc=$(sed -n 's/^RC //p' <<<"$out" | head -1)
  mode=$(sed -n 's/^MODE //p' <<<"$out" | head -1)
  [ -n "$rc" ] || { say "  FAIL  no result from $host for $unit; look at $script.log there"; return 1; }
  if [ "$rc" = 0 ] && grep -q "^OK $unit$" <<<"$out"; then
    APPLIED+=("$host|$unit|$STAMP|${mode:-none}|$binarg|$envfile")
    GATE_LINES=$(grep '^GATE ' <<<"$out" || true)
    return 0
  fi
  if grep -q '^REFUSED' <<<"$out"; then say "  FAIL  $host refused before changing $unit"; fi
  return 1
}

# rollback: undo this run's applies, last first.
rollback() {
  local i e host unit st mode bin envfile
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
fail_phase() { # fail_phase <why>: restore, record, stop
  say "  FAIL  $*"
  if [ "$DRY" = 1 ]; then return 0; fi
  rollback
  state_record "$NET" "$phase" restored "why=$(tr ' ' '_' <<<"$*" | cut -c1-120)"
  die "phase $phase on $NET failed and was restored: $*"
}

seq_health() { ro "$(host_of "$SEQ")" "$R_SEQ_HEALTH" "$(unit_of "$SEQ")" "$SEQ_RPC" "$SEQ_DATA" "$CHAIN"; }
seq_facts() { # sets SEQ_INFO, SEQ_DATA
  SEQ_INFO=$(ro "$(host_of "$SEQ")" "$R_PROBE_UNIT" "$(unit_of "$SEQ")" ZYN_DATA_DIR ZYN_EPOCH_SECS ZYN_MAX_IO ZYN_CUSTODIANS ZYN_CUSTODY_THRESHOLD ZYN_VAULT_PUBLIC ZYN_CUSTODY_CLIENT_KEY ZYN_CUSTODY_CHAIN ZYN_FENCE_KEYS ZYN_CUSTODY_SPEND_OPS ZYN_FENCE_TERM ZYN_EXIT_REVEALS ZYN_ZEBRA_REVEALS "?ZYN_DA_MIRRORS") || die "cannot read $SEQ"
  SEQ_DATA=$(kv env.ZYN_DATA_DIR "$SEQ_INFO")
  ispath "$SEQ_DATA" || SEQ_DATA=""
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
  if [ "$NET" = mainnet ] && [ "$n" -lt 2 ]; then
    warn "the mainnet custodians trust $n replica ($REPLICAS), beside a share: that host plus Contabo could forge an exit attestation and sign. Add a replica on another share host (topology REPLICAS) for a quorum of 2. Your decision; going on with $n."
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
  local commit h u e info facts now skew free used p hosts="" s
  commit=$(git_commit)
  say "== local"
  check "$( { git_clean && echo 0; } || echo 1)" "the tree is committed ($commit)"
  say "== sequencer $SEQ"
  seq_facts
  check "$([ "$(kv active "$SEQ_INFO")" = active ] && echo 0 || echo 1)" "$SEQ is active, runs $(kv bin "$SEQ_INFO") sha256 $(kv sha "$SEQ_INFO" | cut -c1-16)"
  check "$(ispath "$SEQ_DATA" && echo 0 || echo 1)" "its data directory is ${SEQ_DATA:-not a plain absolute path}"
  check "$([ -z "$(kv unsafe "$SEQ_INFO")" ] && echo 0 || echo 1)" "no ZYN_CUSTODY_UNSAFE_BLIND_* override"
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
    check "$([ -z "$(kv unsafe "$info")" ] && echo 0 || echo 1)" "$e: no ZYN_CUSTODY_UNSAFE_BLIND_* override"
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
    $(kv envfiles "$SEQ_INFO" | tr ',' ' ') "$SEQ_DATA" $(kv env.ZYN_EXIT_REVEALS "$SEQ_INFO") $(kv env.ZYN_ZEBRA_REVEALS "$SEQ_INFO") "$(kv env.ZYN_VAULT_PUBLIC "$SEQ_INFO" | sed 's#^$#/var/lib/zyn/vault-public#')"
  for e in $CUSTODIANS $REPLICAS $SCAN $MIRRORS; do
    h=$(host_of "$e") u=$(unit_of "$e")
    info=$(ro "$h" "$R_PROBE_UNIT" "$u" ZYN_CUSTODY_SHARE ZYN_REPLICA_DIR) || continue
    # shellcheck disable=SC2046
    mut "$h" "back up $u (env$( [ -n "$(kv env.ZYN_CUSTODY_SHARE "$info")" ] && echo ", share and policy files"))" "$R_BACKUP" "$STAMP-$u" \
      $(kv envfiles "$info" | tr ',' ' ') $(kv env.ZYN_CUSTODY_SHARE "$info") $(kv env.ZYN_REPLICA_DIR "$info")
  done
  state_record "$NET" 0 passed "seq_sha=$(kv sha "$SEQ_INFO" | cut -c1-16)"
  say "== preflight passed on $NET"
}

# ================================================================ phase 1
phase1() {
  need_prior 1
  local e h u target info dir key pub keys=""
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
  step "1: mirrors, then replicas, on $NET"
  for e in $MIRRORS; do
    h=$(host_of "$e") u=$(unit_of "$e")
    build "$h" zyn-mirror
    apply_unit "$h" "$u" "$(bin_path "$h" zyn-mirror)" - - 60 || fail_phase "$e did not come back"
    # The mirror serves both chains: both indexes must still be there.
    ro "$h" "$R_MIRROR_GATE" "$u" "$MIRROR_PORT" 212 26460 || fail_phase "$e does not serve both chains' indexes"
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
    mut "$h" "make $dir for $u" "$R_MKDIR_OWNED" "$dir" "$(kv user "$info")" || fail_phase "cannot make $dir on $h"
    apply_unit "$h" "$u" "$(bin_path "$h" zyn-object-replica)" "following sequencer handoffs && attesting chain $CHAIN's unpaid exits as replica $pub" \
      "DISAGREES|no ZYN_FENCE_KEYS|attestation not written|attestation not published" 120 \
      "ZYN_REPLICA_DIR=$dir" "ZYN_FENCE_KEYS=$FK" "ZYN_REPLICA_ATTEST_KEY=$key" || fail_phase "$e did not start as a fenced, attesting follower"
    if [ "$DRY" = 1 ]; then
      say "  [dry-run] $h: gate: $u verifies through the last anchor (epoch ${target:-?}) within 90 min, never DISAGREES"
      say "  [dry-run] $(host_of "${MIRRORS%% *}"): gate: the mirror serves chain-$CHAIN/attest/$pub.bin within 30 min"
    elif [[ $target =~ ^[0-9]+$ ]]; then
      ro "$h" "$R_REPLICA_GATE" "$u" "$target" 5400 || fail_phase "$e did not verify through epoch $target"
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
custodian_gate() { echo "share zcash [0-9a-f]{64} serving on && answering only chain $CHAIN requests signed by coordinator [0-9a-f, ]*$1"; }
phase2() {
  need_prior 2
  local sh su st e h u info dir facts ledger changes ids="" ledger_unset="" pinned="" who line addr id c wait why
  seq_facts
  fence_keys
  replica_trust
  sh=$(host_of "$SEQ") su=$(unit_of "$SEQ")
  build "$sh" zyn-custodian zyn-custody-check zyn-object-node
  for e in $CUSTODIANS; do build "$(host_of "$e")" zyn-custodian; done
  step "2: custody window on $NET: ${CUSTODIANS// / then }, then the coordinator $SEQ. Signing pauses until the coordinator is done"
  upload "$sh" "$(bin_path "$sh" zyn-custodian)" "$STAGE/zyn-custodian-tool" || die "upload"
  upload "$sh" "$(bin_path "$sh" zyn-custody-check)" "$STAGE/zyn-custody-check" || die "upload"
  if [ "$DRY" = 1 ]; then
    mut "$sh" "coordinator key $KEY_FILE (made once, 0600)" "$R_KEYGEN" "$STAGE/zyn-custodian-tool" "$KEY_FILE"
    COORD_PUB="<coordinator-pubkey>"
  else
    COORD_PUB=$(rsh "$sh" "$R_KEYGEN" "$STAGE/zyn-custodian-tool" "$KEY_FILE" | sed -n 's/^PUB //p')
    grep -qE '^[0-9a-f]{64}$' <<<"$COORD_PUB" || die "no coordinator public key from $sh"
  fi
  say "  coordinator public key: $COORD_PUB"
  # Custodians, one at a time. A failure restores it and every one before it:
  # the old coordinator then has all its shares again.
  for e in $CUSTODIANS; do
    h=$(host_of "$e") u=$(unit_of "$e")
    # shellcheck disable=SC2086
    info=$(ro "$h" "$R_PROBE_UNIT" "$u" $CUSTODIAN_VARS) || fail_phase "cannot read $e"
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
    apply_unit "$h" "$u" "$(bin_path "$h" zyn-custodian)" "$(custodian_gate "$COORD_PUB")" "WARNING|refusing|cannot|does not start" 90 "${changes[@]}" \
      || fail_phase "$e did not start under the new binary, CU-2 env and the $POLICY_MODE_FIRST policy"
    id=$(sed -n 's/^GATE share zcash \([0-9a-f]\{64\}\) serving on.*/\1/p' <<<"$GATE_LINES" | head -1)
    [ "$DRY" = 1 ] && id="<identifier-of-$u>"
    [ -n "$id" ] || fail_phase "$e did not say its share identifier"
    say "  ok    $e is share $id"
    ids="$ids $id"
    if [ "$ledger" = no ]; then
      # The ledger now exists: take the init switch out at once, and prove it.
      ledger_off "$h" "$(kv envfiles "$info")" || fail_phase "ZYN_CUSTODY_LEDGER_INIT is still in $(kv envfiles "$info") on $h"
    fi
  done
  # The coordinator: pin every address to what answers there.
  if [ "$DRY" = 1 ]; then
    who="(each address in the node's ZYN_CUSTODIANS, asked who answers)"
    say "  [dry-run] $sh: custody-check --who: each address of the node's ZYN_CUSTODIANS, pinned to the identifier that answers there; the Air's ${AIR_ADDR:-(none)} to @${AIR_PIN:-}"
    pinned="<address>@<identifier>,..."
  else
    who=$(ro "$sh" "$R_CUSTODY_CHECK" "$STAGE/zyn-custody-check" "$su" --who || true)
    printf '%s\n' "$who" | sed 's/^/   /'
    local seen=""
    for addr in $(kv env.ZYN_CUSTODIANS "$SEQ_INFO" | tr ',' ' '); do
      addr=${addr%%@*}
      isaddr "$addr" || fail_phase "the node's ZYN_CUSTODIANS holds something that is not host:port"
      line=$(grep -E "^$addr " <<<"$who" | head -1)
      id=$(awk '{print $2}' <<<"$line")
      if [ -n "$AIR_ADDR" ] && [ "$addr" = "$AIR_ADDR" ]; then
        # Done by hand, last: pinned to its share index; phase 2air proves it.
        pinned="${pinned:+$pinned,}$addr@$AIR_PIN"
      elif grep -qE '^[0-9a-f]{64}$' <<<"$id" && grep -qw "$id" <<<"$ids"; then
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
  apply_unit "$sh" "$su" "$(bin_path "$sh" zyn-object-node)" "sealed epoch && anchors signed by [0-9]+ custodian" "HALT|halted|panicked|unsigned request refused" 300 "${changes[@]}" \
    || fail_phase "the coordinator $SEQ did not come back with the CU-2 env"
  # The no-spend check: round one only, as the coordinator.
  if [ "$DRY" = 1 ]; then
    say "  [dry-run] $sh: gate: zyn-custody-check (round one only, nothing signed): at least the threshold commits"
  else
    ro "$sh" "$R_CUSTODY_CHECK" "$STAGE/zyn-custody-check" "$su" | sed 's/^/   /' || fail_phase "fewer than the threshold of custodians answer round one as this coordinator"
  fi
  if [ "$NET" = testnet ]; then wait=$ANCHOR_WAIT_TESTNET; else wait=$ANCHOR_WAIT_MAINNET; fi
  if [ "$DRY" = 1 ]; then
    say "  [dry-run] $sh: gate: an anchor signs and is broadcast within $wait s, with no round-one refusals"
  elif ! out=$(ro "$sh" "$R_LOG_WAIT" "$su" "$wait" "anchor for epoch [0-9]+ .*broadcast" "round one: |spend round one: |unsigned request refused"); then
    if [ "$NET" = testnet ] || grep -q '^FAIL .*round one\|^FAIL .*refused' <<<"$out"; then
      fail_phase "no anchor signed on $NET: $out"
    fi
    warn "no anchor on mainnet within $wait s (perhaps nothing to anchor); the round-one check passed. Watch the next one."
  else
    say "  ok    ${out#OK }"
  fi
  ro "$(host_of "$SCAN")" "$R_SCAN_AGREES" "$(unit_of "$SCAN")" "$SCAN_PORT" 600 >/dev/null || [ "$DRY" = 1 ] || fail_phase "ZynScan stopped agreeing"
  rollback_plan
  state_record "$NET" 2 passed "pub=$COORD_PUB" "air=$([ -n "$AIR_ADDR" ] && echo pending || echo none)"
  [ -z "$AIR_ADDR" ] || air_steps
  say "== phase 2 done on $NET"
}

air_steps() {
  cat <<EOF

== The Air (share 0$AIR_PIN, $AIR_ADDR on the coordinator): by hand, on the Air, now
   The vault runs on two shares until this is done.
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
   6. Then, here: ops/infra-rollout.sh 2air $NET --execute   (round one only, all three)
EOF
}

phase2air() {
  need_prior 2air
  local sh su
  sh=$(host_of "$SEQ") su=$(unit_of "$SEQ")
  [ -n "$AIR_ADDR" ] || die "$NET has no Air"
  build "$sh" zyn-custody-check
  upload "$sh" "$(bin_path "$sh" zyn-custody-check)" "$STAGE/zyn-custody-check" || die "upload"
  if [ "$DRY" = 1 ]; then
    say "  [dry-run] $sh: gate: zyn-custody-check --all (round one only): every custodian, the Air at $AIR_ADDR@$AIR_PIN included"
    return 0
  fi
  ro "$sh" "$R_CUSTODY_CHECK" "$STAGE/zyn-custody-check" "$su" --all | sed 's/^/   /' || die "not every custodian answers round one; the Air is not done (nothing was changed)"
  state_record "$NET" 2air passed
  say "== all $CUSTODIAN_COUNT custodians answer on $NET"
}

# =============================================================== phase 2e
phase2e() {
  need_prior 2e
  local e h u info n sh su c changes dir wait facts
  sh=$(host_of "$SEQ") su=$(unit_of "$SEQ")
  fence_keys
  replica_trust
  COORD_PUB=$(state_field "$(state_last "$NET" 2)" pub)
  [ -n "$COORD_PUB" ] || prereq_fail "no coordinator key recorded by phase 2 on $NET"
  say "== observe logs of the last $ENFORCE_AFTER_DAYS days"
  for e in $CUSTODIANS; do
    h=$(host_of "$e") u=$(unit_of "$e")
    n=$(ro "$h" "$R_LOG_COUNT" "$u" "$ENFORCE_AFTER_DAYS" "$POLICY_WOULD_REFUSE" || echo err)
    check "$([ "$n" = 0 ] && echo 0 || echo 1)" "$e: ${n} 'would refuse' line(s)"
  done
  [ $fails = 0 ] || { [ "$DRY" = 1 ] && say "  WOULD REFUSE: fix the node, not the policy (RUNBOOK 4v)"; [ "$DRY" = 1 ] || die "observe mode would have refused something: fix the node, not the policy"; }
  step "2e: the spend policy to enforce on $NET, one custodian at a time"
  if [ "$NET" = testnet ]; then wait=$ANCHOR_WAIT_TESTNET; else wait=$((ANCHOR_WAIT_MAINNET * 2)); fi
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
    changes=()
    while IFS= read -r c; do changes+=("$c"); done < <(custodian_changes enforce "$h" "$info" "$facts")
    apply_unit "$h" "$u" - "share zcash [0-9a-f]{64} serving on" "WARNING|refusing|cannot|does not start" 90 "${changes[@]}" \
      || fail_phase "$e did not start under enforce"
    if [ "$DRY" = 1 ]; then
      say "  [dry-run] $sh: gate: the next anchor signs within $wait s with $u enforcing, and $u logs no [$POLICY_REFUSED]"
    else
      ro "$sh" "$R_LOG_WAIT" "$su" "$wait" "anchor for epoch [0-9]+ .*broadcast" "spend round one: |round one: " || fail_phase "no anchor signed after $e went to enforce"
      n=$(ro "$h" "$R_LOG_COUNT" "$u" 1 "$POLICY_REFUSED" || echo err)
      [ "$n" = 0 ] || fail_phase "$e refused a spend under enforce"
    fi
  done
  rollback_plan
  state_record "$NET" 2e passed
  [ -z "$AIR_ADDR" ] || say "== the Air: set ZYN_CUSTODY_POLICY=enforce there and restart it the same way (phase 2 steps 3-5)"
  say "== phase 2e done on $NET"
}
IFS= read -r -d '' R_LOG_COUNT <<'REMOTE' || true
# zyn-rollout:log-count
set -u
journalctl -u "$1" --since "-$2 days" --no-pager -o cat 2>/dev/null | grep -cE "$3" || true
REMOTE

# ================================================================ phase 3
phase3() {
  need_prior 3
  local sh su s fence
  fence_keys
  seq_facts
  sh=$(host_of "$SEQ") su=$(unit_of "$SEQ")
  build "$sh" zyn-object-node
  build "$(host_of "$SCAN")" zynscan
  step "3: fencing on $SEQ (term 0, lease $FENCE_LEASE s), then ZynScan"
  upload "$(host_of "$SCAN")" "$(bin_path "$(host_of "$SCAN")" zynscan)" "$STAGE/zynscan-preflight" || die "upload"
  mut "$(host_of "$SCAN")" "the new ZynScan replays the journal on 127.0.0.1:18093 and must agree first" "$R_SCAN_PREFLIGHT" "$STAGE/zynscan-preflight" "$(unit_of "$SCAN")" \
    || die "the new ZynScan does not agree with the node; nothing was changed"
  apply_unit "$sh" "$su" "$(bin_path "$sh" zyn-object-node)" "sealed epoch && fencing ON — term 0" "fencing OFF|HALT|halted|panicked" 300 \
    "ZYN_FENCE_KEYS=$FK" "ZYN_FENCE_LEASE_SECS=$FENCE_LEASE" || fail_phase "$SEQ did not come back fenced"
  if [ "$DRY" = 0 ]; then
    s=$(seq_health) || fail_phase "$SEQ unhealthy after fencing: $(grep FAIL <<<"$s" | head -1)"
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
  state_record "$NET" 3 passed "fence_lease=$FENCE_LEASE"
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
systemctl start "zyn-backup@$c.service" || { journalctl -u "zyn-backup@$c.service" -n 15 --no-pager -o cat; echo "FAIL the first backup failed"; exit 1; }
line=$(journalctl -u "zyn-backup@$c.service" -n 30 --no-pager -o cat | grep -E "sealed, sent to .* as " | tail -1)
[ -n "$line" ] || { echo "FAIL zyn-backup did not say where it sent the backup"; exit 1; }
echo "SENT ${line##* as }" | cut -d" " -f1-2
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
    prereq_fail "on $sh, copy ops/backup/backup.env.example to $f (mode 600) and fill it: ZYN_BACKUP_TO is the PUBLIC half of an offline key (zyn-seal keygen on a machine that is not a server), ZYN_BACKUP_DEST somewhere off this box"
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
  name=$(rsh "$sh" "$R_BACKUP_RUN" "$CHAIN" | tee /dev/stderr | sed -n 's/^SENT //p' | head -1) || true
  # The name comes from the host and becomes part of a local path: only
  # zyn-backup's own shape is taken (zyn-backup-<chain>-<UTC %Y%m%dT%H%M%SZ>.zsl).
  if [ -n "$name" ] && ! [[ $name =~ ^zyn-backup-$CHAIN-[0-9]{8}T[0-9]{6}Z\.zsl$ ]]; then
    mut "$sh" "backup timer off" "$R_BACKUP_OFF" "$CHAIN"
    state_record "$NET" 3b restored "why=the_host_named_its_backup_out_of_shape"
    die "the host named its backup '$(printf '%s' "$name" | tr -cd 'A-Za-z0-9._/-' | cut -c1-80)', which is not zyn-backup's name for chain $CHAIN; nothing was fetched, the timer is off"
  fi
  [ -n "$name" ] || { mut "$sh" "backup timer off" "$R_BACKUP_OFF" "$CHAIN"; state_record "$NET" 3b restored; die "the first backup did not complete; the timer is off again"; }
  if [ -z "$BACKUP_FROM" ] || [ -z "$BACKUP_IDENTITY" ]; then
    state_record "$NET" 3b installed "backup=$name"
    die "backup $name taken and the timer runs. The round trip is not proven yet: run this phase again with --backup-from <where $name went, as reached from here> --backup-identity <offline key file>"
  fi
  [ -r "$BACKUP_IDENTITY" ] || die "cannot read $BACKUP_IDENTITY"
  "$ZYN_CARGO" build --release -p zynzapd --bin zyn-seal || die "the local build of zyn-seal failed"
  tmp=$(mktemp -d)
  if ZYN_SEAL=$PWD/target/release/zyn-seal bash ops/backup/zyn-restore stage --from "$BACKUP_FROM/$name" --identity "$BACKUP_IDENTITY" --stage "$tmp/stage"; then
    ls "$tmp/stage/data/"notes-"$CHAIN"-*.tree >/dev/null 2>&1 || warn "the backup holds no vault note trees: a standby would rebuild them for days"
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
  local h=$ALERT_HOST triple bindir
  triple=$(host_triple "$h")
  bindir=target/$triple/release
  bash ops/alerts-setup.sh selftest || die "ops/alerts-setup.sh selftest failed"
  build "$h" zyn-alertd zyn-watchdog zyn-alertctl
  step "4: alerts on $h (ops/alerts-setup.sh)"
  if [ "$DRY" = 1 ]; then
    say "  [dry-run] local: ops/alerts-setup.sh install $h $bindir"
    say "  [dry-run] local: ops/alerts-setup.sh start $h   (refuses while a <PUT ... HERE> placeholder is left on $h)"
    say "  [dry-run] local: ops/alerts-setup.sh test $h; ops/alerts-setup.sh verify $h"
    say "  [dry-run] if verify fails: $h: alerts-off (stop the relay and watchers, remove the alert drop-ins)"
    return 0
  fi
  bash ops/alerts-setup.sh install "$h" "$bindir" || die "alerts-setup install failed on $h (it changes nothing before its checks pass)"
  if ! bash ops/alerts-setup.sh start "$h"; then
    state_record "$NET" 4 waiting "why=placeholders_or_tunnel_key"
    die "alerts are installed on $h but not started: fill the <PUT ... HERE> placeholders and the tunnel key there (RUNBOOK: Alerts), then run phase 4 again"
  fi
  if ! bash ops/alerts-setup.sh test "$h" || ! bash ops/alerts-setup.sh verify "$h"; then
    mut "$h" "alerts off" "$R_ALERTS_OFF"
    state_record "$NET" 4 restored
    die "the alerts on $h did not verify; they were switched off again"
  fi
  state_record "$NET" 4 passed "host=$h"
  say "== phase 4 done: restart the zyn-* units on $h at a time of your choosing so their alert drop-ins apply"
}

# ================================================================ phase 5
pkey() { sed -n "s/^$1=//p" "$PROPOSAL" | tail -1; }
phase5() {
  need_prior 5
  local P E H W T commit consts k v want s now left e h u sh su facts tip cur
  P=$(NET_PREFIX "$NET")
  PROPOSAL=${PROPOSAL:-$STATE_DIR/proposal-$NET.txt}
  [ -f "$PROPOSAL" ] || die "no proposal $PROPOSAL: run ops/infra-activation-scan.sh $NET first"
  [ "$(pkey format)" = 1 ] || die "$PROPOSAL is not a format 1 proposal"
  [ "$(pkey chain)" = "$CHAIN" ] || die "$PROPOSAL is for chain $(pkey chain), not $CHAIN"
  E=$(pkey "${P}_HARDENING_FROM") H=$(pkey "${P}_OUTPUT_REFS_FROM") W=$(pkey "${P}_WITNESS_FROM") T=$(pkey "${P}_TYPED_FROM")
  isnum "$E" || die "$PROPOSAL has no ${P}_HARDENING_FROM"
  [ -z "$H" ] || isnum "$H" || die "$PROPOSAL: ${P}_OUTPUT_REFS_FROM is not a number"
  isnum "$W" || die "$PROPOSAL: ${P}_WITNESS_FROM is not a number"
  [ -z "$T" ] || isnum "$T" || die "$PROPOSAL: ${P}_TYPED_FROM is not a number"
  [ "$(pkey "${P}_EXIT_RULES_FROM")" = "$E" ] || die "the proposal's exit rules epoch differs from its hardening epoch"
  if [ "$(pkey verdict)" != clean ] && [ $REVIEWED = 0 ]; then
    die "the proposal's verdict is $(pkey verdict): read its findings (ops/infra-activation-scan.sh printed them), then pass --findings-reviewed"
  fi
  seq_facts
  sh=$(host_of "$SEQ") su=$(unit_of "$SEQ")
  build "$sh" zyn-object-node zyn-activation-scan
  build "$(host_of "$SCAN")" zynscan
  for e in $REPLICAS; do build "$(host_of "$e")" zyn-object-replica; done
  step "5: the activation build on $NET (epoch $E): followers first, the sequencer last"
  upload "$sh" "$(bin_path "$sh" zyn-activation-scan)" "$STAGE/zyn-activation-scan" || die "upload"
  if [ "$DRY" = 1 ]; then
    say "  [dry-run] $sh: gate: the uploaded build's constants equal the proposal: ${P}_HARDENING_FROM=$E ${P}_EXIT_RULES_FROM=$E ${P}_OUTPUT_REFS_FROM=${H:-unset} ${P}_WITNESS_FROM in {$W, $E}"
    consts="(from the build)"
  else
    consts=$(ro "$sh" "$R_CONSTS" "$STAGE/zyn-activation-scan") || die "cannot read the build's constants"
    want=0
    for k in HARDENING_FROM EXIT_RULES_FROM; do
      v=$(kv "${P}_$k" "$consts")
      [ "$v" = "$E" ] || die "the build has ${P}_$k=$v, the proposal $E: set the constant, rebuild, commit"
      [ "$v" = 18446744073709551615 ] || want=1
    done
    if [ -n "$H" ]; then
      [ "$(kv "${P}_OUTPUT_REFS_FROM" "$consts")" = "$H" ] || die "the build has ${P}_OUTPUT_REFS_FROM=$(kv "${P}_OUTPUT_REFS_FROM" "$consts"), the proposal $H"
    fi
    v=$(kv "${P}_WITNESS_FROM" "$consts")
    [ "$v" = "$W" ] || [ "$v" = "$E" ] || die "the build has ${P}_WITNESS_FROM=$v: it must stay $W (off) or be $E"
    if [ -n "$T" ]; then
      # EVM signatures move to the typed rendering at T. The replicas take this
      # build below before the sequencer, so none is left checking the old one.
      [ "$(kv "${P}_TYPED_FROM" "$consts")" = "$T" ] || die "the build has ${P}_TYPED_FROM=$(kv "${P}_TYPED_FROM" "$consts"), the proposal $T"
    fi
    [ $want = 1 ] || die "every constant is still u64::MAX: nothing to activate"
    if [ "$NET" = mainnet ]; then
      for k in HARDENING_FROM EXIT_RULES_FROM OUTPUT_REFS_FROM WITNESS_FROM TYPED_FROM; do
        v=$(state_field "$(state_last testnet 5)" "TESTNET_$k")
        [ "$(kv "TESTNET_$k" "$consts")" = "$v" ] || die "this build's TESTNET_$k is $(kv "TESTNET_$k" "$consts"), testnet runs $v: the mainnet build must not change testnet's rules"
      done
    fi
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
  if [ -n "$H" ]; then
    facts=$(ro "$sh" "$R_ZCASH_FACTS" "$ZEBRA_PORT" "$SEQ_DATA" "$CHAIN" || true)
    tip=$(kv zcash_tip "$facts") cur=$(kv bridge_cursor "$facts")
    isnum "$tip" || { prereq_fail "cannot read the Zcash tip on $sh"; tip=$H; }
    [ -z "$cur" ] || isnum "$cur" || { prereq_fail "the bridge cursor on $sh is not a number"; cur=""; }
    [ -z "$cur" ] || [ "$cur" -lt "$H" ] || prereq_fail "the bridge cursor $cur is past $H"
    [ $(( (H - tip) * 25 )) -ge $((MIN_LEAD_HOURS * 3600)) ] || prereq_fail "Zcash height $H is under $MIN_LEAD_HOURS h away (tip $tip)"
    say "  ok    Zcash height $H is above the tip ($tip) and the bridge cursor (${cur:-none})"
  fi
  for e in $REPLICAS; do
    h=$(host_of "$e") u=$(unit_of "$e")
    apply_unit "$h" "$u" "$(bin_path "$h" zyn-object-replica)" "following sequencer handoffs" "DISAGREES" 120 || fail_phase "$e did not come back"
    [ "$DRY" = 1 ] || ro "$h" "$R_REPLICA_GATE" "$u" "$(anchored_epoch)" 5400 || fail_phase "$e does not verify"
  done
  upload "$(host_of "$SCAN")" "$(bin_path "$(host_of "$SCAN")" zynscan)" "$STAGE/zynscan-preflight" || die "upload"
  mut "$(host_of "$SCAN")" "the new ZynScan replays the journal from genesis on a spare port and must agree" "$R_SCAN_PREFLIGHT" "$STAGE/zynscan-preflight" "$(unit_of "$SCAN")" \
    || fail_phase "the activation build's ZynScan does not agree with the history"
  apply_unit "$(host_of "$SCAN")" "$(unit_of "$SCAN")" "$(bin_path "$(host_of "$SCAN")" zynscan)" - - 60 || fail_phase "$SCAN did not come back"
  [ "$DRY" = 1 ] || ro "$(host_of "$SCAN")" "$R_SCAN_AGREES" "$(unit_of "$SCAN")" "$SCAN_PORT" 1200 || fail_phase "$SCAN does not agree"
  apply_unit "$sh" "$su" "$(bin_path "$sh" zyn-object-node)" "sealed epoch" "HALT|halted|panicked" 300 || fail_phase "$SEQ did not come back"
  [ "$DRY" = 1 ] || seq_health >/dev/null || fail_phase "$SEQ unhealthy on the activation build"
  rollback_plan
  local rec="epoch=$E"
  for k in HARDENING_FROM EXIT_RULES_FROM OUTPUT_REFS_FROM WITNESS_FROM TYPED_FROM; do rec="$rec ${P}_$k=$(kv "${P}_$k" "$consts")"; done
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
  0) phase0 ;; 1) phase1 ;; 2) phase2 ;; 2air) phase2air ;; 2e) phase2e ;;
  3) phase3 ;; 3b) phase3b ;; 4) phase4 ;; 5) phase5 ;; 5c) phase5c ;;
esac
if [ "$DRY" = 0 ]; then
  for e in $SEQ $SCAN $MIRRORS $REPLICAS $CUSTODIANS; do
    rsh "$(host_of "$e")" "$R_CLEAN_STAGE" "$STAGE" >/dev/null 2>&1 || true
  done
fi
