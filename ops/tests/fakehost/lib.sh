# shellcheck shell=bash
# The fake hosts' world for ops/tests/infra-rollout.test.sh. Sourced by the
# stubs in fakehost/bin (systemctl, journalctl, curl, systemd-run, ...) and by
# the fake binaries in fakehost/tools. The rollout's REAL remote scripts run
# against it: nothing here answers a script by its tag.
#
# A host is a directory $FAKE_DIR/hosts/<name>: its files live under it at
# their real paths (fake-ssh maps /etc, /root, /var, /usr/local, /proc, /run
# and /mnt/c into it), plus
#   .units/<unit>   what the unit is: kind, exec, envfile, user, chain, ...
#   .state/<unit>   how it runs: active, pid, inv, exec, started, model state
#   .journal        <ts>\t<unit>\t<invocation>\t<message>, one per line
#   .transient/<n>  transient units (systemd-run)
# One clock for the whole world: real time plus $FAKE_DIR/world/offset, which
# the sleep stub advances instead of sleeping.
#
# Behaviour knobs (environment, read when something happens):
#   FAIL_UNIT=<unit>        that unit dies at start on the new build
#   FAIL_ENFORCE=<h>:<u>    that custodian dies at start under enforce
#   REFUSE_ENFORCE=<h>:<u>  under enforce, it refuses every anchor spend
#   WOULD_REFUSE=<h>:<u>    under observe, it logs "would refuse" on every spend
#   AIR_STATE=old|new|down  the mainnet Air (default old)
#   NO_ANCHORS=<chain>      that chain's node never anchors
#   ANCHOR_SECS=<n>         seconds between anchor rounds (default 60)
#   WHO_BAD=1               127.0.0.1:8311 answers --who as a share nobody upgraded
#   SCAN_DISAGREES=1, PREFLIGHT_DISAGREES=1, REPLICA_DISAGREES=1
#   ZCASH_TIP=<n> (default 3600000), TIP_EPOCH=<n>, FENCE_STATE=<s>
#   JOURNAL_BROKEN=<host>   journalctl fails there
#   CONSTS_E, CONSTS_H, CONSTS_T, CONSTS_MAIN_E, CONSTS_MAIN_H, CONSTS_EXTRA (zyn-activation-scan consts)
#   HOSTILE_NAME            zyn-backup names its backup this
P=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
MAX=18446744073709551615

fh_now() {
  local o=0
  [ ! -f "$FAKE_DIR/world/offset" ] || read -r o < "$FAKE_DIR/world/offset"
  echo $(( $(/bin/date +%s) + o ))
}
fh_advance() {
  local o
  o=$(cat "$FAKE_DIR/world/offset" 2>/dev/null || echo 0)
  echo $((o + $1)) > "$FAKE_DIR/world/offset.t" && /bin/mv -f "$FAKE_DIR/world/offset.t" "$FAKE_DIR/world/offset"
}
hroot() { echo "$FAKE_DIR/hosts/$1"; }
hosts() { ls "$FAKE_DIR/hosts" 2>/dev/null; }
units_of() { ls "$(hroot "$1")/.units" 2>/dev/null; }
kvget() { # <file> <key>: the first key=value's value, with builtins only (fast)
  local l
  [ -f "$1" ] || return 0
  while IFS= read -r l || [ -n "$l" ]; do
    case $l in "$2="*) printf '%s\n' "${l#*=}"; return 0 ;; esac
  done < "$1"
}
udef() { kvget "$FAKE_DIR/hosts/$1/.units/$2" "$3"; }
has_unit() { [ -f "$FAKE_DIR/hosts/$1/.units/$2" ]; }
ust() { kvget "$FAKE_DIR/hosts/$1/.state/$2" "$3"; }
ust_set() {
  local f
  f="$(hroot "$1")/.state/$2"
  mkdir -p "$(dirname "$f")"; touch "$f"
  { grep -v "^$3=" "$f"; echo "$3=$4"; } > "$f.t"; /bin/mv -f "$f.t" "$f"
}
jlog() { # <host> <unit> <message>: a journal line now, under the unit's invocation
  printf '%s\t%s\t%s\t%s\n' "$(fh_now)" "$2" "$(ust "$1" "$2" inv)" "$3" >> "$(hroot "$1")/.journal"
}
is_active() { [ "$(ust "$1" "$2" active)" = yes ]; }
is_new() { grep -q '^# fake-zyn ' "$1" 2>/dev/null; }
uexec() { # the binary the unit's ExecStart names; our drop-in wins
  local d
  d="$(hroot "$1")/etc/systemd/system/$2.service.d/zz-zyn-rollout.conf"
  if [ -f "$d" ]; then sed -n 's/^ExecStart=\(..*\)$/\1/p' "$d" | tail -1 | awk '{print $1}'; else udef "$1" "$2" exec; fi
}
# The env-adopt drop-in (ops/lib/infra-rollout-lib.sh): it clears the unit's
# Environment= lines and adds an EnvironmentFile=, as systemd reads drop-ins.
uenvdrop() { echo "$(hroot "$1")/etc/systemd/system/$2.service.d/zyn-rollout-envfile.conf"; }
uenvfiles() { # <host> <unit>: the env files, in order, one per line
  local d
  d=$(uenvdrop "$1" "$2")
  udef "$1" "$2" envfile | grep . || true
  [ ! -f "$d" ] || sed -n 's/^EnvironmentFile=\(..*\)$/\1/p' "$d"
}
uenvironment() { # <host> <unit>: the Environment= words still in force
  local d
  d=$(uenvdrop "$1" "$2")
  if [ -f "$d" ] && grep -qx 'Environment=' "$d"; then return 0; fi
  udef "$1" "$2" environment
}
uenv() { # <host> <unit> <VAR>: from the running process's environment
  local pid
  pid=$(ust "$1" "$2" pid)
  [ -n "$pid" ] && [ "$pid" != 0 ] || return 0
  tr '\0' '\n' < "$(hroot "$1")/proc/$pid/environ" 2>/dev/null | sed -n "s/^$3=//p" | head -1
}
key_pub() { sed -n 's/^pub=//p' "$1" 2>/dev/null | head -1; }
share_id() { sed -n 's/^id=//p' "$1"/share-*.bin 2>/dev/null | head -1; }
matches() { case ",$1," in *",$2,"*) return 0 ;; esac; return 1; }   # <list> <item>

# ---------------------------------------------------------------- systemd
fh_start() { # <host> <unit>
  local h=$1 u=$2 H exe ef pid
  H=$(hroot "$h")
  exe=$(uexec "$h" "$u")
  pid=$(( $(cat "$FAKE_DIR/world/pid" 2>/dev/null || echo 4000) + 1 ))
  echo "$pid" > "$FAKE_DIR/world/pid"
  mkdir -p "$H/proc/$pid"
  # Environment= first, then the env file: a later setting wins (systemd's order).
  { uenvironment "$h" "$u" | tr ' ' '\n' | grep '='
    uenvfiles "$h" "$u" | while IFS= read -r ef; do [ ! -f "$ef" ] || grep -E '^[A-Za-z_][A-Za-z0-9_]*=' "$ef"; done
  } | awk -F= '{ k = $1; if (!(k in v)) o[++n] = k; v[k] = $0 } END { for (i = 1; i <= n; i++) print v[o[i]] }' | tr '\n' '\0' > "$H/proc/$pid/environ"
  ust_set "$h" "$u" pid "$pid"
  ust_set "$h" "$u" inv "$(printf 'inv%029d' "$pid")"
  ust_set "$h" "$u" active yes
  ust_set "$h" "$u" exec "$exe"
  ust_set "$h" "$u" started "$(fh_now)"
  if [ ! -f "$exe" ]; then jlog "$h" "$u" "Failed to locate executable $exe"; fh_dies "$h" "$u"; return 0; fi
  case $(udef "$h" "$u" kind) in
    custodian) m_custodian_start "$h" "$u" ;;
    node) m_node_start "$h" "$u" ;;
    replica) m_replica_start "$h" "$u" ;;
    mirror) jlog "$h" "$u" "zyn-mirror: serving on 127.0.0.1:8181" ;;
    zynscan) jlog "$h" "$u" "zynscan: serving on 127.0.0.1:$(udef "$h" "$u" port)" ;;
    oneshot) m_oneshot "$h" "$u" ;;
  esac
}
fh_dies() { ust_set "$1" "$2" active no; ust_set "$1" "$2" pid 0; }
fh_stop() {
  is_active "$1" "$2" && jlog "$1" "$2" "Stopping."
  fh_dies "$1" "$2"
}

# ---------------------------------------------------------------- custodian
cust_die() { jlog "$1" "$2" "zyn-custodian: $3"; fh_dies "$1" "$2"; }
m_custodian_start() {
  local h=$1 u=$2 exe dir id lst chain pol fvk sol blind mtext held coords
  exe=$(ust "$h" "$u" exec)
  dir=$(uenv "$h" "$u" ZYN_CUSTODY_SHARE) lst=$(uenv "$h" "$u" ZYN_CUSTODY_LISTEN)
  id=$(share_id "$dir") sol=$(uenv "$h" "$u" ZYN_CUSTODY_SOLANA_SHARE)
  held="zcash $id"
  [ -z "$sol" ] || held="$held, solana $(share_id "$sol")"
  if ! is_new "$exe"; then
    jlog "$h" "$u" "zyn-custodian: share $held serving on $lst — it signs a share on request and holds no quorum"
    return 0
  fi
  [ "${FAIL_UNIT:-}" != "$u" ] || { cust_die "$h" "$u" "cannot start (FAIL_UNIT)"; return 0; }
  chain=$(uenv "$h" "$u" ZYN_CUSTODY_CHAIN)
  [ -n "$chain" ] || { cust_die "$h" "$u" "ZYN_CUSTODY_CHAIN is required"; return 0; }
  if [ "$chain" = 26460 ] && [ -n "$sol" ]; then cust_die "$h" "$u" "a Solana/Bitcoin share on chain 26460 does not start without ZYN_CUSTODY_UNSAFE_BLIND_SOL_BTC_MAINNET"; return 0; fi
  pol=$(uenv "$h" "$u" ZYN_CUSTODY_POLICY)
  if [ -z "$pol" ] || [ "$pol" = off ]; then
    if [ "$chain" = 26460 ]; then cust_die "$h" "$u" "a mainnet custodian does not start without ZYN_CUSTODY_POLICY"; return 0; fi
    jlog "$h" "$u" "zyn-custodian: no spend policy (ZYN_CUSTODY_POLICY unset): this custodian signs blind requests and refuses spend requests"
  else
    fvk=$(uenv "$h" "$u" ZYN_CUSTODY_VAULT_FVK)
    [ -f "$fvk" ] || { cust_die "$h" "$u" "ZYN_CUSTODY_VAULT_FVK is required with ZYN_CUSTODY_POLICY (the vault viewing key file, viewing.hex)"; return 0; }
    if [ ! -f "$dir/outflow.jsonl" ]; then
      if [ "$(uenv "$h" "$u" ZYN_CUSTODY_LEDGER_INIT)" = yes ]; then
        : > "$dir/outflow.jsonl"; : > "$dir/outflow.created"
        jlog "$h" "$u" "zyn-custodian: created an empty outflow ledger at $dir/outflow.jsonl — unset ZYN_CUSTODY_LEDGER_INIT now"
      else
        cust_die "$h" "$u" "$dir/outflow.jsonl: no outflow ledger; refusing to start an empty one without ZYN_CUSTODY_LEDGER_INIT=yes"; return 0
      fi
    fi
    if [ "$chain" = 26460 ]; then
      # infra-fix-engine: observe (or enforce with blind allowed) on 26460 needs
      # the blind override; two replica keys at quorum two, or the single-replica
      # override; and the fence keys.
      if { [ "$pol" = observe ] || [ "$(uenv "$h" "$u" ZYN_CUSTODY_BLIND)" = allow ]; } && [ "$(uenv "$h" "$u" ZYN_CUSTODY_UNSAFE_BLIND_MAINNET)" != yes-sign-anything-the-coordinator-sends ]; then
        cust_die "$h" "$u" "observe on chain 26460 signs what it would refuse: it does not start without ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=yes-sign-anything-the-coordinator-sends"; return 0
      fi
      local nk q
      nk=$(uenv "$h" "$u" ZYN_CUSTODY_REPLICA_KEYS | tr ',' '\n' | grep -c . || true) q=$(uenv "$h" "$u" ZYN_CUSTODY_REPLICA_QUORUM)
      if [ "$nk" -lt 1 ]; then cust_die "$h" "$u" "ZYN_CUSTODY_REPLICA_KEYS is empty"; return 0; fi
      if [ "$nk" -lt 2 ] || [ "${q:-1}" -lt 2 ]; then
        if [ "$(uenv "$h" "$u" ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA)" = yes-one-replica-can-invent-exits ]; then
          jlog "$h" "$u" "zyn-custodian: WARNING: ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA is set — this mainnet custodian trusts $nk replica key(s) with quorum ${q:-1}: that replica's host and the coordinator together can invent exits up to the caps"
        else
          cust_die "$h" "$u" "a mainnet custodian needs 2 replica keys at quorum 2 (or ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA): it does not start"; return 0
        fi
      fi
      [ -n "$(uenv "$h" "$u" ZYN_FENCE_KEYS)" ] || { cust_die "$h" "$u" "ZYN_FENCE_KEYS is empty: a mainnet custodian does not start without the fence keys"; return 0; }
    fi
    [ "$(uenv "$h" "$u" ZYN_CUSTODY_EXIT_SIGNERS)" != threshold ] || jlog "$h" "$u" "zyn-custodian: WARNING: ZYN_CUSTODY_EXIT_SIGNERS=threshold — an exit payment needs only the threshold"
    if [ "$pol" = enforce ] && [ "${FAIL_ENFORCE:-}" = "$h:$u" ]; then cust_die "$h" "$u" "cannot read the attestation file (FAIL_ENFORCE)"; return 0; fi
    blind=$(uenv "$h" "$u" ZYN_CUSTODY_BLIND)
    [ -n "$blind" ] || { [ "$pol" = enforce ] && blind=refuse || blind=allow; }
    if [ "$pol" = enforce ]; then mtext=enforce; else mtext="observe (signs what it would refuse, and logs it)"; fi
    jlog "$h" "$u" "zyn-custodian: spend policy $mtext — caps 100000000 zat per transaction, 200000000 per 24 h, fees 1000000 per 24 h; last 24 h: 0 out, 0 in fees; blind requests $([ "$blind" = allow ] && echo served || echo refused)"
  fi
  jlog "$h" "$u" "zyn-custodian: share $held serving on $lst — it signs a share on request and holds no quorum"
  coords=$(uenv "$h" "$u" ZYN_CUSTODY_COORDINATORS | sed 's/,/, /g')
  jlog "$h" "$u" "zyn-custodian: answering only chain $chain requests signed by coordinator $coords"
}
# cust_answer <chain> <address> <coordinator pub> <spend: yes|no> <signed: yes|no>
# One custodian's round one, as the coordinator at that address sees it:
# "OK <host> <unit>" (or "OK air"), or "ERR <message>". The custodian logs what
# the real one logs.
cust_answer() {
  local chain=$1 addr=$2 pub=$3 spend=$4 signed=$5 owner h u exe pol blind
  owner=$(fx_addr_owner "$chain" "$addr")
  if [ "$owner" = air ]; then
    case ${AIR_STATE:-old} in
      down) echo "ERR $addr: Connection refused (os error 111)" ;;
      old) if [ "$signed" = yes ]; then echo "ERR $addr: unknown op (this custodian predates signed requests)"; else echo "OK air"; fi ;;
      *) echo "OK air" ;;
    esac
    return 0
  fi
  [ -n "$owner" ] || { echo "ERR $addr: Connection refused (os error 111)"; return 0; }
  h=${owner% *} u=${owner#* }
  is_active "$h" "$u" || { echo "ERR $addr: Connection refused (os error 111)"; return 0; }
  exe=$(ust "$h" "$u" exec)
  if ! is_new "$exe"; then
    if [ "$signed" = yes ]; then echo "ERR $addr: unknown op (this custodian predates signed requests)"; else echo "OK $h $u"; fi
    return 0
  fi
  if [ "$signed" = no ]; then
    if [ -n "$(uenv "$h" "$u" ZYN_CUSTODY_COORDINATORS)" ]; then
      jlog "$h" "$u" "zyn-custodian: refused a request: unsigned request refused"; echo "ERR $addr: unsigned request refused"; return 0
    fi
    echo "OK $h $u"; return 0
  fi
  matches "$(uenv "$h" "$u" ZYN_CUSTODY_COORDINATORS)" "$pub" || { jlog "$h" "$u" "zyn-custodian: refused a request: not signed by a coordinator this custodian answers"; echo "ERR $addr: refused: not a coordinator this custodian answers"; return 0; }
  [ "$(uenv "$h" "$u" ZYN_CUSTODY_CHAIN)" = "$chain" ] || { jlog "$h" "$u" "zyn-custodian: refused a request: wrong chain"; echo "ERR $addr: refused: wrong chain"; return 0; }
  pol=$(uenv "$h" "$u" ZYN_CUSTODY_POLICY) blind=$(uenv "$h" "$u" ZYN_CUSTODY_BLIND)
  [ -n "$blind" ] || { [ "$pol" = enforce ] && blind=refuse || blind=allow; }
  if [ "$spend" = no ]; then
    if [ "$blind" = refuse ]; then
      jlog "$h" "$u" "zyn-custodian: refused a blind request: this custodian signs only spend requests it can read — update the coordinator"
      echo "ERR $addr: refused: this custodian signs only spend requests it can read"; return 0
    fi
    [ -z "$pol" ] || jlog "$h" "$u" "zyn-custodian: signing a blind request (a bare sighash this custodian cannot read) — set ZYN_CUSTODY_BLIND=refuse once the coordinator sends spend requests"
    echo "OK $h $u"; return 0
  fi
  if [ -z "$pol" ] || [ "$pol" = off ]; then
    jlog "$h" "$u" "zyn-custodian: refused spend round 1: no spend policy"; echo "ERR $addr: refused: no spend policy"; return 0
  fi
  if [ "$pol" = enforce ] && [ "${REFUSE_ENFORCE:-}" = "$h:$u" ]; then
    jlog "$h" "$u" "zyn-custodian: refused an anchor spend: the anchor's fence lineage is not the one this custodian knows"
    echo "ERR $addr: refused an anchor spend: the anchor's fence lineage is not the one this custodian knows"; return 0
  fi
  if [ "$pol" = observe ] && [ "${WOULD_REFUSE:-}" = "$h:$u" ]; then
    jlog "$h" "$u" "zyn-custodian: observe mode — would refuse, signing anyway: zyn-custodian: refused an anchor spend: over the cap"
  fi
  echo "OK $h $u"
}
signer_id() { # <"host unit" | air>: its share identifier
  if [ "$1" = air ]; then printf 'f6%.0s' $(seq 32); else share_id "$(uenv "${1% *}" "${1#* }" ZYN_CUSTODY_SHARE)"; fi
}
cust_signed() { # <host> <unit> <spend>: round two
  local pol
  [ "$1" != air ] || return 0
  pol=$(uenv "$1" "$2" ZYN_CUSTODY_POLICY)
  if [ "$3" = yes ] && [ -n "$pol" ] && [ "$pol" != off ] && is_new "$(ust "$1" "$2" exec)"; then
    jlog "$1" "$2" "zyn-custodian: signed an anchor spend: outflow 0 zat (fee 10000), 0 payment(s)"
  fi
}

# ---------------------------------------------------------------- node
m_node_start() {
  local h=$1 u=$2 exe cust n thr
  exe=$(ust "$h" "$u" exec)
  if is_new "$exe" && [ "${FAIL_UNIT:-}" = "$u" ]; then jlog "$h" "$u" "zyn-object-node: HALT (FAIL_UNIT)"; fh_dies "$h" "$u"; return 0; fi
  if is_new "$exe" && [ "$(udef "$h" "$u" chain)" = 26460 ] && [ "$(uenv "$h" "$u" ZYN_FENCE_LEASE_SECS)" -gt 600 ] 2>/dev/null; then
    jlog "$h" "$u" "zyn-object-node: ZYN_FENCE_LEASE_SECS over 600 on 26460: refusing to start"; fh_dies "$h" "$u"; return 0
  fi
  cust=$(uenv "$h" "$u" ZYN_CUSTODIANS) thr=$(uenv "$h" "$u" ZYN_CUSTODY_THRESHOLD)
  n=$(tr ',' '\n' <<<"$cust" | grep -c . || true)
  [ -z "$cust" ] || jlog "$h" "$u" "zynzapd: anchors signed by $n custodian(s), threshold ${thr:-2} — this box holds no share"
  if is_new "$exe" && [ -n "$(uenv "$h" "$u" ZYN_FENCE_KEYS)" ]; then
    jlog "$h" "$u" "zyn-object-node: fencing ON — term 0, lease $(uenv "$h" "$u" ZYN_FENCE_LEASE_SECS) s"
  fi
  ust_set "$h" "$u" lastseal "$(fh_now)"
  ust_set "$h" "$u" lastanchor "$(fh_now)"
  jlog "$h" "$u" "zyn-object-node: sealed epoch $(ust "$h" "$u" epoch)"
}
m_node_tick() {
  local h=$1 u=$2 now last steps i ep la k
  now=$(fh_now) last=$(ust "$h" "$u" lastseal)
  [ -n "$last" ] || last=$now
  steps=$(( (now - last) / 10 ))
  if [ "$steps" -gt 0 ]; then
    ep=$(ust "$h" "$u" epoch)
    i=0
    while [ $i -lt "$steps" ] && [ $i -lt 50 ]; do ep=$((ep + 1)); i=$((i + 1)); done
    ust_set "$h" "$u" epoch "$ep"
    jlog "$h" "$u" "zyn-object-node: sealed epoch $ep"
    ust_set "$h" "$u" lastseal $((last + steps * 10))
  fi
  matches "${NO_ANCHORS:-}" "$(udef "$h" "$u" chain)" && return 0
  la=$(ust "$h" "$u" lastanchor)
  [ -n "$la" ] || la=$now
  k=$(( (now - la) / ${ANCHOR_SECS:-60} ))
  i=0
  while [ $i -lt "$k" ] && [ $i -lt 4 ]; do anchor_round "$h" "$u"; i=$((i + 1)); done
  [ "$k" -le 0 ] || ust_set "$h" "$u" lastanchor $((la + k * ${ANCHOR_SECS:-60}))
}
anchor_round() {
  local h=$1 u=$2 chain exe spend=no signed=no pub thr e addr r ok="" nok=0 o ep what
  chain=$(udef "$h" "$u" chain) exe=$(ust "$h" "$u" exec)
  if is_new "$exe"; then signed=yes; [ "$(uenv "$h" "$u" ZYN_CUSTODY_SPEND_OPS)" = on ] && spend=yes; fi
  pub=$(key_pub "$(uenv "$h" "$u" ZYN_CUSTODY_CLIENT_KEY)")
  thr=$(uenv "$h" "$u" ZYN_CUSTODY_THRESHOLD); thr=${thr:-2}
  if [ "$spend" = yes ]; then what="spend round one"; else what="round one"; fi
  for e in $(uenv "$h" "$u" ZYN_CUSTODIANS | tr ',' ' '); do
    addr=${e%%@*}
    if [ "$signed" = yes ] && [ "$e" = "$addr" ]; then
      jlog "$h" "$u" "zyn-custody: $what: $addr: no custodian identifier pinned — write it as host:port@<share index>"; continue
    fi
    r=$(cust_answer "$chain" "$addr" "$pub" "$spend" "$signed")
    case $r in
      "OK "*) r=${r#OK }; ok="$ok $(signer_id "$r"):${r/ /:}"; nok=$((nok + 1)) ;;
      *) jlog "$h" "$u" "zyn-custody: $what: ${r#ERR }" ;;
    esac
  done
  if [ "$nok" -lt "$thr" ]; then jlog "$h" "$u" "zynzapd: anchor broadcast deferred: $nok of $thr custodians answered round one"; return 0; fi
  # Round two: the <threshold> lowest identifiers that answered, as the real
  # coordinator takes them (r1.keys().take(threshold), zyn-custody payout.rs).
  for o in $(tr ' ' '\n' <<<"$ok" | grep . | sort | head -"$thr"); do
    o=${o#*:}
    if [ "$o" = air ]; then cust_signed air - "$spend"; else cust_signed "${o%%:*}" "${o#*:}" "$spend"; fi
  done
  ep=$(ust "$h" "$u" epoch)
  jlog "$h" "$u" "zynzapd: anchor for epoch $ep (root $P) broadcast as tx$ep from Orchard"
  ust_set "$h" "$u" anchored "$ep"
}
node_of_chain() { # <chain>: "<host> <unit>" of that chain's sequencer
  local h u
  for h in $(hosts); do for u in $(units_of "$h"); do
    [ "$(udef "$h" "$u" kind)" = node ] && [ "$(udef "$h" "$u" chain)" = "$1" ] && { echo "$h $u"; return 0; }
  done; done
}

# ---------------------------------------------------------------- followers
m_replica_start() {
  local h=$1 u=$2 exe c key pub
  exe=$(ust "$h" "$u" exec) c=$(udef "$h" "$u" chain)
  if is_new "$exe" && [ "${FAIL_UNIT:-}" = "$u" ]; then jlog "$h" "$u" "zyn-object-replica: DISAGREES (FAIL_UNIT)"; fh_dies "$h" "$u"; return 0; fi
  if is_new "$exe" && [ -z "$(uenv "$h" "$u" ZYN_FENCE_KEYS)" ]; then jlog "$h" "$u" "zyn-object-replica: no ZYN_FENCE_KEYS: handoffs are not checked"; fi
  jlog "$h" "$u" "zyn-object-replica: following sequencer handoffs of chain $c from the mirror"
  key=$(uenv "$h" "$u" ZYN_REPLICA_ATTEST_KEY)
  if is_new "$exe" && [ -n "$key" ]; then
    pub=$(key_pub "$key")
    jlog "$h" "$u" "zyn-object-replica: attesting chain $c's unpaid exits as replica $pub"
    ust_set "$h" "$u" attest "$pub"
  else
    ust_set "$h" "$u" attest ""
  fi
  ust_set "$h" "$u" verified 0
}
m_replica_tick() {
  local h=$1 u=$2 n a
  n=$(node_of_chain "$(udef "$h" "$u" chain)")
  [ -n "$n" ] || return 0
  a=$(ust "${n% *}" "${n#* }" anchored)
  if [ -n "${REPLICA_DISAGREES:-}" ]; then jlog "$h" "$u" "zyn-object-replica: epoch $a DISAGREES with the sequencer's root"; return 0; fi
  if [ -n "$a" ] && [ "$a" != "$(ust "$h" "$u" verified)" ]; then
    jlog "$h" "$u" "zyn-object-replica: verified through epoch $a"
    ust_set "$h" "$u" verified "$a"
  fi
}
m_oneshot() { # zyn-backup@<chain>: one run, then inactive
  local h=$1 u=$2 c
  c=${u#*@}
  jlog "$h" "$u" "zyn-backup: 12 file(s) sealed, sent to dir:/backups as ${HOSTILE_NAME:-zyn-backup-$c-20261108T120000Z.zsl}"
  fh_dies "$h" "$u"
}

# fh_tick: let the world run up to now (every node seals and anchors, every
# replica follows). Each journalctl, curl and custody-check calls it.
fh_tick() {
  local h u k now last
  # Nothing happens unless the clock moved since the last tick.
  now=$(fh_now)
  last=0; [ ! -f "$FAKE_DIR/world/lasttick" ] || read -r last < "$FAKE_DIR/world/lasttick"
  [ "$now" != "$last" ] || return 0
  echo "$now" > "$FAKE_DIR/world/lasttick"
  [ -f "$FAKE_DIR/world/index" ] || return 0
  # Nodes first (they seal and anchor), then the replicas that follow them.
  while read -r h u k; do
    [ "$k" = node ] && is_active "$h" "$u" && m_node_tick "$h" "$u"
  done < "$FAKE_DIR/world/index"
  while read -r h u k; do
    [ "$k" = replica ] && is_active "$h" "$u" && m_replica_tick "$h" "$u"
  done < "$FAKE_DIR/world/index"
  return 0
}

# The topology (fx_addr_owner) and the seeds live in the fixture.
# shellcheck disable=SC1090
if [ -n "${FAKE_FIXTURE:-}" ] && ! type fx_addr_owner >/dev/null 2>&1; then . "$FAKE_FIXTURE"; fi
