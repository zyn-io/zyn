# shellcheck shell=bash
# Shared by ops/infra-rollout.sh and ops/infra-activation-scan.sh. Sourced, never run.
#
# Conventions kept from object-*-rollout.sh and harden-hosts.sh:
#   * a remote script goes over ssh's stdin as `bash -s`; its arguments travel
#     on stdin too (`set -- <quoted args>`), never on the ssh command line, so
#     cmd.exe on the Windows box cannot mangle them;
#   * a `wsl:` host is the Windows box's WSL distro `zyn`, as root;
#   * an upload to WSL lands in the ssh user's own Windows profile and is taken
#     from there by name (never a glob over C:\Users\*), and every install
#     checks the bytes against the local build (sha256);
#   * the binary a unit runs is read from its ExecStart, never assumed;
#   * every file replaced is kept beside itself as <name>.bak-<stamp>;
#   * a replace runs detached on the host, so a dropped ssh session leaves the
#     host to finish or restore by itself.
#
# Bash 3.2 (the Mac's): no associative arrays, no mapfile.

: "${STAMP:=$(date +%Y%m%d-%H%M%S)}"
: "${ZYN_SSH:=ssh}"
: "${ZYN_SCP:=scp}"
: "${ZYN_CARGO:=cargo}"
: "${STATE_DIR:=${ZYN_ROLLOUT_STATE:-$HOME/.zyn-rollout}}"
ssh_opts=(-o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=4 -o BatchMode=yes)

# ---------------------------------------------------------------- hosts
HETZNER=${HETZNER:-root@168.119.53.39}   # aarch64: testnet 212 sequencer, mirror, custodian share 01
CONTABO=${CONTABO:-root@95.111.240.24}   # x86_64: mainnet 26460 sequencer, vault coordinator
WINDOWS=${WINDOWS:-tobia@192.168.1.21}   # WSL distro zyn, x86_64: custodian share 03, mainnet replica

host_target() {
  case $1 in
    hetzner) echo "$HETZNER" ;;
    contabo) echo "$CONTABO" ;;
    wsl) echo "wsl:$WINDOWS" ;;
    *) echo "unknown host $1" >&2; return 1 ;;
  esac
}
host_triple() {
  case $1 in
    hetzner) echo aarch64-unknown-linux-gnu ;;
    contabo|wsl) echo x86_64-unknown-linux-gnu ;;
    *) echo "unknown host $1" >&2; return 1 ;;
  esac
}
chain_of() { case $1 in testnet) echo 212 ;; mainnet) echo 26460 ;; *) return 1 ;; esac; }
NET_PREFIX() { case $1 in testnet) echo TESTNET ;; mainnet) echo MAINNET ;; esac; }

# ============================================================================
# TOPOLOGY BLOCK: units as observed read-only on 8 Nov 2026. Phase 0 checks
# every one of them against the hosts and refuses on any difference.
# ============================================================================
topology() {
  NET=$1
  CHAIN=$(chain_of "$NET") || die "testnet or mainnet, not $NET"
  KEY_FILE=/etc/zyn/custody-client.key       # the coordinator key (CU-2), made in phase 2
  MIRROR_PORT=8181 SCAN_PORT=8093
  MIRRORS="hetzner:zyn-mirror"               # serves both chains
  case $NET in
    testnet)
      SEQ=hetzner:zyn-object-node SEQ_RPC=8499 ZEBRA_PORT=18232
      SCAN=hetzner:zynscan
      REPLICAS="contabo:zyn-object-replica"
      # The testnet Zcash vault's custodians, in upgrade order.
      CUSTODIANS="hetzner:zyn-custodian contabo:zyn-custodian-testnet wsl:zyn-custodian"
      AIR_ADDR="" AIR_PIN=""
      CUSTODY_ZEBRA=""                       # host=host:port for ZYN_CUSTODY_ZEBRA; none known on testnet
      FENCE_LEASE=120 ALERT_HOST=hetzner ;;
    mainnet)
      SEQ=contabo:zyn-object-mainnet SEQ_RPC=8599 ZEBRA_PORT=8232
      SCAN=contabo:zynscan-mainnet
      # The custodians trust these replicas' exit attestations. One, beside
      # share 03, is a drain path with Contabo: add a second (another share
      # host) here, e.g. "wsl:zyn-object-replica-main hetzner:zyn-object-replica-main".
      REPLICAS="wsl:zyn-object-replica-main"
      # Hetzner 01 (8212 on Contabo) and Windows 03 (8211) by script; the Air
      # 02 (8213) by hand, last. Never fewer than two working shares.
      CUSTODIANS="hetzner:zyn-custodian-main wsl:zyn-custodian-main"
      AIR_ADDR=127.0.0.1:8213 AIR_PIN=2
      # Only WSL has a mainnet Zebra: its custodian checks lapses against it.
      CUSTODY_ZEBRA="wsl=127.0.0.1:8232"
      # One mirror only: a lease would pause mainnet while it is down. 0 =
      # the fence on sight, no pause (standby report). User decision.
      FENCE_LEASE=0 ALERT_HOST=contabo ;;
  esac
  EXTRA_COORDINATORS=""   # other coordinator public keys this vault's custodians answer (comma-separated)
  CUSTODIAN_COUNT=$(( $(wc -w <<<"$CUSTODIANS") + $([ -n "$AIR_ADDR" ] && echo 1 || echo 0) ))
}
# ============================================================================

# ---------------------------------------------------------------- output
say() { printf '%s\n' "$*"; }
die() { printf 'STOPPED: %s\n' "$*" >&2; exit 1; }
warn() { printf 'WARN: %s\n' "$*" >&2; }

qargs() {
  local a out=""
  for a in "$@"; do out+="$(printf '%q' "$a") "; done
  printf '%s' "$out"
}
tag_of() { sed -n 's/^# zyn-rollout:\([a-z0-9-]*\).*/\1/p' <<<"$1" | head -1; }

# rsh <host> <script text> [args...]: run the script as root on the host.
rsh() {
  local host=$1 body=$2 target pre
  shift 2
  target=$(host_target "$host") || return 1
  pre="set -- $(qargs "$@")"
  if [[ $target == wsl:* ]]; then
    printf '%s\n%s\n' "$pre" "$body" | "$ZYN_SSH" "${ssh_opts[@]}" "${target#wsl:}" wsl -d zyn -u root -- bash -s | tr -d '\r\000'
  else
    printf '%s\n%s\n' "$pre" "$body" | "$ZYN_SSH" "${ssh_opts[@]}" "$target" bash -s
  fi
}

# ro: a read-only remote script. It runs in a dry run too.
ro() { rsh "$@"; }

# mut <host> <label> <script> [args...]: a remote script that changes something.
# A dry run prints it and runs nothing.
mut() {
  local host=$1 label=$2 body=$3
  shift 3
  if [ "${DRY:-1}" = 1 ]; then
    say "  [dry-run] $host: $label"
    say "            $(tag_of "$body") $(qargs "$@")"
    return 0
  fi
  say "  -- $host: $label"
  rsh "$host" "$body" "$@"
}

# upload <host> <local file> <remote path>: copy, then the remote checks sha256.
upload() {
  local host=$1 src=$2 dst=$3 target want
  target=$(host_target "$host") || return 1
  want=$(shasum -a 256 "$src" | cut -d' ' -f1)
  if [ "${DRY:-1}" = 1 ]; then
    say "  [dry-run] $host: upload $(basename "$src") (sha256 $want) -> $dst"
    return 0
  fi
  rsh "$host" "$R_MKSTAGE" "$(dirname "$dst")" || return 1
  if [[ $target == wsl:* ]]; then
    local win=${target#wsl:}
    win=${win%@*}
    "$ZYN_SCP" "${ssh_opts[@]}" "$src" "${target#wsl:}:zyn-rollout-upload.bin" || return 1
    rsh "$host" "$R_WSL_TAKE" "$win" "$dst" "$want"
  else
    "$ZYN_SCP" "${ssh_opts[@]}" "$src" "$target:$dst" || return 1
    rsh "$host" "$R_SHA_CHECK" "$dst" "$want"
  fi
}

# --------------------------------------------------------------- state
# One line per result: <utc> <net> <phase> <passed|failed|restored|installed> commit=<sha> [k=v ...]
state_file() { echo "$STATE_DIR/state.log"; }
state_record() {
  local net=$1 phase=$2 result=$3
  shift 3
  [ "${DRY:-1}" = 1 ] && { say "  [dry-run] would record: $net $phase $result $*"; return 0; }
  mkdir -p "$STATE_DIR"; chmod 700 "$STATE_DIR"
  # One line, whatever a host printed into the values: no newline can start a
  # forged record, and every field stays one word.
  local extra
  extra=$(printf '%s' "$*" | tr '\n\r\t' '   ' | tr -cd 'A-Za-z0-9 _.,:=@/<>+-')
  printf '%s %s %s %s commit=%s %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$net" "$phase" "$result" "$(git_commit)" "$extra" >> "$(state_file)"
}
# state_last <net> <phase>: the last line for it, or nothing.
state_last() {
  [ -f "$(state_file)" ] || return 0
  awk -v n="$1" -v p="$2" '$2 == n && $3 == p { l = $0 } END { if (l) print l }' "$(state_file)"
}
state_passed() { # <net> <phase> [commit]: the last result is "passed" (for that commit)
  local l
  l=$(state_last "$1" "$2")
  [ -n "$l" ] || return 1
  [ "$(awk '{print $4}' <<<"$l")" = passed ] || return 1
  [ -z "${3:-}" ] || grep -q " commit=$3 " <<<"$l "
}
state_field() { # <line> <key>
  tr ' ' '\n' <<<"$1" | sed -n "s/^$2=//p" | head -1
}
state_age_secs() { # <line>: seconds since it was written
  local t
  t=$(awk '{print $1}' <<<"$1")
  echo $(( $(date -u +%s) - $(date -u -j -f %Y-%m-%dT%H:%M:%SZ "$t" +%s 2>/dev/null || date -u -d "$t" +%s) ))
}

# Values a host printed are untrusted: these say whether one has the one shape
# the script may use it as (a number, a path, an address, a hex key).
isnum() { [[ ${1:-} =~ ^[0-9]+$ ]]; }
ispath() { [[ ${1:-} =~ ^/[A-Za-z0-9._/-]+$ ]] && [[ $1 != *..* ]]; }
isaddr() { [[ ${1:-} =~ ^[A-Za-z0-9.-]+:[0-9]{1,5}$ ]]; }
ishex64() { [[ ${1:-} =~ ^[0-9a-f]{64}$ ]]; }
numor() { if isnum "${1:-}"; then echo "$1"; else echo "${2:-}"; fi; }

git_commit() { git rev-parse --short=12 HEAD 2>/dev/null || echo unknown; }
git_clean() { git diff --quiet HEAD -- 2>/dev/null; }

# ----------------------------------------------------- remote scripts
# Each starts with a tag line, which the dry run prints and the test harness
# keys its answers on. Arguments are $1.. as set by rsh.

IFS= read -r -d '' R_MKSTAGE <<'REMOTE' || true
# zyn-rollout:mkstage
set -eu
install -d -m 700 "$1"
REMOTE

IFS= read -r -d '' R_SHA_CHECK <<'REMOTE' || true
# zyn-rollout:sha-check
set -eu
[ "$(sha256sum "$1" | cut -d" " -f1)" = "$2" ] || { echo "$1: sha256 is not the local build; removed" >&2; rm -f "$1"; exit 1; }
chmod 755 "$1"
REMOTE

IFS= read -r -d '' R_WSL_TAKE <<'REMOTE' || true
# zyn-rollout:wsl-take
set -eu
src="/mnt/c/Users/$1/zyn-rollout-upload.bin"
[ -f "$src" ] || { echo "no upload at $src" >&2; exit 1; }
install -m 755 "$src" "$2" && rm -f "$src"
[ "$(sha256sum "$2" | cut -d" " -f1)" = "$3" ] || { echo "$2: sha256 is not the local build; removed" >&2; rm -f "$2"; exit 1; }
REMOTE

# probe-unit <unit> [VAR ...]: what the unit is and runs, as k=v lines. Only
# the named variables are read from the running process, and only names on
# the list below: never a secret.
IFS= read -r -d '' R_PROBE_UNIT <<'REMOTE' || true
# zyn-rollout:probe-unit
set -u
unit=$1; shift
allowed=" ZYN_DATA_DIR ZYN_CHAIN_ID ZYN_EPOCH_SECS ZYN_MAX_IO ZYN_CUSTODY_SHARE ZYN_CUSTODY_LISTEN ZYN_CUSTODY_CHAIN ZYN_CUSTODY_POLICY ZYN_CUSTODY_BLIND ZYN_CUSTODY_VAULT_FVK ZYN_CUSTODY_CLIENT_KEY ZYN_CUSTODIANS ZYN_CUSTODY_THRESHOLD ZYN_VAULT_PUBLIC ZYN_CUSTODY_SPEND_OPS ZYN_CUSTODY_MAX_TX_ZAT ZYN_FENCE_KEYS ZYN_FENCE_LEASE_SECS ZYN_REPLICA_DIR ZYN_SCAN_DATA ZYN_CUSTODY_COORDINATORS ZYN_ZEBRA_HOST ZYN_ZEBRA_PORT ZYN_NETWORK ZYN_LISTEN ZYN_CUSTODY_LEDGER_INIT ZYN_CUSTODY_SOLANA_SHARE ZYN_CUSTODY_BITCOIN_SHARE ZYN_CUSTODY_TREASURY_SHARE ZYN_CUSTODY_REPLICA_KEYS ZYN_CUSTODY_REPLICA_QUORUM ZYN_REPLICA_ATTEST_KEY ZYN_CUSTODY_ZEBRA ZYN_TREASURY_POLICY ZYN_FENCE_TERM ZYN_EXIT_REVEALS ZYN_ZEBRA_REVEALS "
frag=$(systemctl show -p FragmentPath --value "$unit" 2>/dev/null)
[ -n "$frag" ] || { echo "exists=no"; exit 0; }
echo "exists=yes"
echo "active=$(systemctl is-active "$unit" 2>/dev/null)"
bin=$(systemctl show -p ExecStart --value "$unit" | grep -oE "path=[^ ;]+" | head -1 | cut -d= -f2)
echo "bin=$bin"
[ -n "$bin" ] && [ -f "$bin" ] && echo "sha=$(sha256sum "$bin" | cut -d" " -f1)"
echo "user=$(systemctl show -p User --value "$unit")"
ef=$(systemctl show -p EnvironmentFiles --value "$unit" | tr " " "\n" | grep "^/" | grep -v "/etc/zyn/alerts.env" || true)
echo "envfiles=$(echo $ef | tr " " ",")"
pid=$(systemctl show -p MainPID --value "$unit")
echo "pid=$pid"
for v in "$@"; do
  # ?NAME: only whether the unit's env file sets it (for secrets: never the value).
  case "$v" in
    \?*)
      n=${v#\?} has=no
      for f in $ef; do grep -q "^$n=" "$f" 2>/dev/null && has=yes; done
      echo "set.$n=$has"; continue ;;
  esac
  case "$allowed" in *" $v "*) ;; *) echo "refused-var=$v"; continue ;; esac
  if [ "$pid" != 0 ] && [ -r "/proc/$pid/environ" ]; then
    val=$(tr "\0" "\n" < "/proc/$pid/environ" | sed -n "s/^$v=//p" | head -1)
    echo "env.$v=$val"
  fi
done
unsafe_re="^ZYN_CUSTODY_UNSAFE_BLIND_(MAINNET|TREASURY_MAINNET|SOL_BTC_MAINNET)="
if [ "$pid" != 0 ] && [ -r "/proc/$pid/environ" ] && tr "\0" "\n" < "/proc/$pid/environ" | grep -qE "$unsafe_re"; then echo "unsafe=running"; fi
for f in $ef; do grep -qE "$unsafe_re" "$f" 2>/dev/null && echo "unsafe=$f"; done
true
REMOTE

# host-facts <path...>: clock, free disk where each path lives, and its size.
IFS= read -r -d '' R_HOST_FACTS <<'REMOTE' || true
# zyn-rollout:host-facts
set -u
echo "now=$(date +%s)"
for p in "$@"; do
  [ -e "$p" ] || { echo "missing=$p"; continue; }
  echo "free_kb.$p=$(df -Pk "$p" | awk "NR==2{print \$4}")"
  echo "used_kb.$p=$(du -sk "$p" 2>/dev/null | cut -f1)"
done
REMOTE

# seq-health <unit> <rpc port> <data dir> <chain>
IFS= read -r -d '' R_SEQ_HEALTH <<'REMOTE' || true
# zyn-rollout:seq-health
set -u
unit=$1 port=$2 data=$3 chain=$4
systemctl is-active --quiet "$unit" || { echo "FAIL $unit is not active"; exit 1; }
[ ! -e "$data/chain-$chain.halted" ] || { echo "FAIL $data/chain-$chain.halted exists: the node halted on purpose; find out why first"; exit 1; }
journalctl -u "$unit" --since "-15 min" --no-pager -o cat | grep -q "sealed epoch" || { echo "FAIL $unit has not sealed in 15 min"; exit 1; }
rpc() { curl -s -m 15 -H content-type:application/json -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$1\",\"params\":[]}" "127.0.0.1:$port"; }
st=$(rpc zyn_status) || { echo "FAIL zyn_status did not answer"; exit 1; }
an=$(rpc zyn_anchors || echo '{}')
python3 - "$st" "$an" "$chain" <<'PY'
import json, sys
r = json.loads(sys.argv[1])["result"]
try:
    a = json.loads(sys.argv[2]).get("result") or []
except Exception:
    a = []
bad = []
if r.get("chain") != int(sys.argv[3]):
    bad.append("the node is chain %s" % r.get("chain"))
if r.get("reconciled") is not True:
    bad.append("books not reconciled")
if r.get("sync_error"):
    bad.append("sync_error: %s" % str(r.get("sync_error"))[:80])
if r.get("fence") == "fenced":
    bad.append("the node is fenced")
for k in ("epoch", "seq", "anchored_epoch", "term", "fence", "synced_to", "state_root"):
    print("%s=%s" % (k, r.get(k)))
if a:
    last = max(a, key=lambda x: x.get("epoch", 0))
    print("anchor=%s:%s" % (last.get("epoch"), last.get("root")))
for b in bad:
    print("FAIL " + b)
sys.exit(1 if bad else 0)
PY
REMOTE

# scan-agrees <unit> <port> <secs>: ZynScan replays to the node root.
IFS= read -r -d '' R_SCAN_AGREES <<'REMOTE' || true
# zyn-rollout:scan-agrees
set -u
unit=$1 port=$2 secs=$3
end=$((SECONDS + secs))
while [ $SECONDS -lt $end ]; do
  systemctl is-active --quiet "$unit" || { echo "FAIL $unit is not active"; exit 1; }
  if curl -s -m 10 "127.0.0.1:$port/api/summary" | python3 -c "import json,sys; sys.exit(0 if json.load(sys.stdin).get("agrees") is True else 1)" 2>/dev/null; then
    echo "OK $unit agrees: true"; exit 0
  fi
  sleep 10
done
echo "FAIL $unit does not report agrees: true after $secs s"; exit 1
REMOTE

# replica-gate <unit> <target epoch> <secs>: verified through it, never DISAGREES.
IFS= read -r -d '' R_REPLICA_GATE <<'REMOTE' || true
# zyn-rollout:replica-gate
set -u
unit=$1 target=$2 secs=$3
id=$(systemctl show -p InvocationID --value "$unit")
end=$((SECONDS + secs))
while [ $SECONDS -lt $end ]; do
  systemctl is-active --quiet "$unit" || { echo "FAIL $unit is not active"; exit 1; }
  log=$(journalctl "_SYSTEMD_INVOCATION_ID=$id" --no-pager -o cat || true)
  if grep -qF DISAGREES <<<"$log"; then grep -F DISAGREES <<<"$log" | tail -3; echo "FAIL $unit DISAGREES"; exit 1; fi
  n=$(grep -oE "verified through epoch [0-9]+" <<<"$log" | tail -1 | grep -oE "[0-9]+$" || true)
  if [ -n "$n" ] && [ "$n" -ge "$target" ]; then echo "OK $unit verified through epoch $n"; exit 0; fi
  sleep 15
done
echo "FAIL $unit has not verified through epoch $target in $secs s"; exit 1
REMOTE

# mirror-gate <unit> <port> <chain...>: active and serving each index.
IFS= read -r -d '' R_MIRROR_GATE <<'REMOTE' || true
# zyn-rollout:mirror-gate
set -u
unit=$1 port=$2; shift 2
systemctl is-active --quiet "$unit" || { echo "FAIL $unit is not active"; exit 1; }
for c in "$@"; do
  code=$(curl -s -m 10 -o /dev/null -w "%{http_code}" "127.0.0.1:$port/chain-$c/index")
  [ "$code" = 200 ] || { echo "FAIL $unit answers $code for chain-$c/index"; exit 1; }
done
echo "OK $unit serves $*"
REMOTE

# custodian-files <share dir> <user>: shares owner-only and readable by the unit,
# the viewing key beside them, and whether the outflow ledger exists yet.
IFS= read -r -d '' R_CUSTODIAN_FILES <<'REMOTE' || true
# zyn-rollout:custodian-files
set -u
dir=$1 user=${2:-root}
[ -n "$user" ] || user=root
[ -d "$dir" ] || { echo "FAIL no share directory $dir"; exit 1; }
n=0
for f in "$dir"/share-*.bin; do
  [ -f "$f" ] || continue
  n=$((n + 1))
  o=$(stat -c %U "$f"); m=$(stat -c %a "$f")
  echo "share=$(basename "$f") owner=$o mode=$m"
  [ "$o" = "$user" ] || [ "$user" = root ] || echo "FAIL $f is owned by $o, the unit runs as $user"
done
[ "$n" = 1 ] || echo "FAIL $dir holds $n shares (exactly one)"
[ -f "$dir/public.bin" ] || echo "FAIL no public.bin in $dir"
if [ -f "$dir/viewing.hex" ]; then
  echo "viewing=present mode=$(stat -c %a "$dir/viewing.hex") chars=$(tr -d "[:space:]" < "$dir/viewing.hex" | wc -c | tr -d " ")"
else
  echo "viewing=missing"
fi
[ -f "$dir/outflow.created" ] && echo "ledger=present" || echo "ledger=none"
[ -f "$dir/treasury.created" ] && echo "treasury_ledger=present" || echo "treasury_ledger=none"
true
REMOTE

# chmod-shares <share dir>: CU-4, a readable share no longer loads.
IFS= read -r -d '' R_CHMOD_SHARES <<'REMOTE' || true
# zyn-rollout:chmod-shares
set -eu
dir=$1
for f in "$dir"/share-*.bin "$dir"/public.bin "$dir"/viewing.hex; do
  [ -f "$f" ] || continue
  [ "$(stat -c %a "$f")" = 600 ] && continue
  chmod 600 "$f" && echo "chmod 600 $f"
done
true
REMOTE

# backup <name> <path...>: one owner-only tarball under /root, its sha256 printed.
IFS= read -r -d '' R_BACKUP <<'REMOTE' || true
# zyn-rollout:backup
set -eu
name=$1; shift
out=/root/zyn-rollout-backup-$name.tgz
[ ! -e "$out" ] || { echo "EXISTS $out $(sha256sum "$out" | cut -d" " -f1)"; exit 0; }
umask 077
paths=""
for p in "$@"; do [ -e "$p" ] && paths="$paths $p"; done
[ -n "$paths" ] || { echo "FAIL nothing to back up for $name"; exit 1; }
# The journal is on every mirror and is large: the state beside it is what matters.
tar czf "$out" --exclude="*/journal/*" --exclude="*/mainnet-da/*" $paths
echo "BACKUP $out $(sha256sum "$out" | cut -d" " -f1)"
REMOTE

# env-stage <env file> <stamp> [KEY=VALUE | -KEY ...]: write <file>.new-<stamp>
# with the changes, owner and mode kept. Prints what changes. Values are ours
# and not secret; nothing already in the file is printed.
IFS= read -r -d '' R_ENV_STAGE <<'REMOTE' || true
# zyn-rollout:env-stage
set -eu
f=$1 stamp=$2; shift 2
[ -f "$f" ] || { echo "FAIL no env file $f"; exit 1; }
if grep -qE "^ZYN_CUSTODY_UNSAFE_BLIND_(MAINNET|TREASURY_MAINNET|SOL_BTC_MAINNET)=" "$f"; then
  echo "FAIL $f sets $(grep -oE "^ZYN_CUSTODY_UNSAFE_BLIND_[A-Z_]+" "$f" | head -1); this rollout never runs a mainnet share blind. Remove it by hand."; exit 1
fi
new=$f.new-$stamp
cp -p "$f" "$new"
chmod 600 "$new"
changed=0
for c in "$@"; do
  case "$c" in
    -*) k=${c#-} v= op=unset ;;
    *=*) k=${c%%=*} v=${c#*=} op=set ;;
    *) echo "FAIL bad change $c"; rm -f "$new"; exit 1 ;;
  esac
  printf "%s" "$k" | grep -qE "^ZYN_[A-Z0-9_]+$" || { echo "FAIL bad key $k"; rm -f "$new"; exit 1; }
  case "$k" in ZYN_CUSTODY_UNSAFE_BLIND_*) echo "FAIL refusing to set $k"; rm -f "$new"; exit 1 ;; esac
  [ -z "$v" ] || printf "%s\n" "$v" | grep -qE "^[A-Za-z0-9:,.@/_=+-]*$" || { echo "FAIL bad value for $k"; rm -f "$new"; exit 1; }
  cur=$(sed -n "s/^$k=//p" "$new" | tail -1)
  has=$(grep -c "^$k=" "$new" || true)
  if [ $op = set ]; then
    [ "$has" = 1 ] && [ "$cur" = "$v" ] && continue
    grep -v "^$k=" "$new" > "$new.t" || true
    printf "%s=%s\n" "$k" "$v" >> "$new.t"
    cat "$new.t" > "$new"; rm -f "$new.t"
    echo "SET $k=$v"; changed=1
  else
    [ "$has" = 0 ] && continue
    grep -v "^$k=" "$new" > "$new.t" || true
    cat "$new.t" > "$new"; rm -f "$new.t"
    echo "UNSET $k"; changed=1
  fi
done
if [ $changed = 0 ]; then rm -f "$new"; echo "UNCHANGED $f"; else echo "STAGED $new"; fi
REMOTE

# apply <unit> <stamp> <bin|-> <staged|-> <sha|-> <envfile|-> <envnew|-> <gate> <bad> <secs> <wantenv>
# Run detached (see apply_unit). Stops the unit, puts in the env file and the
# binary, starts it and waits for the gate. On any failure it puts the old
# ones back and starts the unit again. The gate is "-" (active for 10 s) or
# regexes joined by " && ", each of which must match this start's log.
# A binary another unit also runs is never replaced in place: the new one is
# installed beside it and only this unit is pointed at it (a drop-in).
IFS= read -r -d '' R_APPLY <<'REMOTE' || true
# zyn-rollout:apply
set -u
unit=$1 stamp=$2 bin=$3 staged=$4 want=$5 envfile=$6 envnew=$7 gate=$8 bad=$9 secs=${10} wantenv=${11}
dropin=/etc/systemd/system/$unit.service.d/zz-zyn-rollout.conf
refuse() { echo "REFUSED $*"; exit 2; }
[ -n "$(systemctl show -p FragmentPath --value "$unit")" ] || refuse "no unit $unit"
es=$(systemctl show -p ExecStart --value "$unit")
mode=none others=""
if [ "$bin" != - ]; then
  grep -qF "path=$bin " <<<"$es" || refuse "$unit does not run $bin"
  [ -s "$staged" ] || refuse "no staged binary $staged"
  [ "$(sha256sum "$staged" | cut -d" " -f1)" = "$want" ] || refuse "$staged is not the binary that was sent"
  [ ! -e "$bin.bak-$stamp" ] || refuse "$bin.bak-$stamp exists"
  for u in $(systemctl list-units --type=service --all --no-legend --plain | awk "{print \$1}"); do
    [ "$u" = "$unit.service" ] && continue
    systemctl show -p ExecStart --value "$u" 2>/dev/null | grep -qF "path=$bin " && others="$others ${u%.service}"
  done
  if [ -n "$others" ]; then mode=split; else mode=inplace; fi
fi
if [ "$envfile" != - ]; then
  [ -f "$envnew" ] || refuse "no staged env $envnew"
  [ ! -e "$envfile.bak-$stamp" ] || refuse "$envfile.bak-$stamp exists"
fi
echo "MODE $mode"
systemctl stop "$unit" || refuse "systemctl stop $unit failed; nothing was changed"
env_done=0 bin_done=none
restore() {
  echo "FAILED $*"
  journalctl -u "$unit" -n 20 --no-pager -o cat 2>/dev/null | sed "s/^/  log: /" || true
  systemctl stop "$unit" 2>/dev/null || true
  [ $env_done = 1 ] && cat "$envfile.bak-$stamp" > "$envfile"
  case $bin_done in
    inplace) install -m 755 "$bin.bak-$stamp" "$bin" || echo "RESTORE of $bin FAILED" ;;
    split) rm -f "$dropin"; systemctl daemon-reload ;;
  esac
  systemctl start "$unit" || true
  sleep 5
  if systemctl is-active --quiet "$unit"; then echo "RESTORED $unit runs its previous binary and env"; else echo "RESTORE-INCOMPLETE $unit is not active: journalctl -u $unit"; fi
  exit 1
}
if [ "$envfile" != - ]; then
  cp -p "$envfile" "$envfile.bak-$stamp" || restore "cannot back up $envfile"
  echo "BACKUP $envfile.bak-$stamp"
  cat "$envnew" > "$envfile" && chmod 600 "$envfile" && rm -f "$envnew" || restore "cannot write $envfile"
  env_done=1
fi
case $mode in
  inplace)
    cp -p "$bin" "$bin.bak-$stamp" || restore "cannot back up $bin"
    echo "BACKUP $bin.bak-$stamp"
    install -m 755 "$staged" "$bin" || restore "cannot install $bin"
    bin_done=inplace ;;
  split)
    side=$bin-$stamp
    install -m 755 "$staged" "$side" || restore "cannot install $side"
    line=$(systemctl cat "$unit" | grep -E "^ExecStart=" | tail -1)
    grep -qF "$bin" <<<"$line" || restore "cannot find $bin in the ExecStart of $unit"
    mkdir -p "$(dirname "$dropin")"
    printf "[Service]\nExecStart=\nExecStart=%s\n" "${line#ExecStart=}" | sed "s#$bin#$side#" > "$dropin"
    systemctl daemon-reload
    bin_done=split
    systemctl show -p ExecStart --value "$unit" | grep -qF "path=$side " || restore "the drop-in did not take"
    echo "SPLIT $unit now runs $side; $bin stays for:$others" ;;
esac
systemctl start "$unit" || restore "systemctl start $unit failed"
id=$(systemctl show -p InvocationID --value "$unit")
end=$((SECONDS + secs)) t0=$SECONDS
while :; do
  sleep 3
  systemctl is-active --quiet "$unit" || restore "$unit stopped"
  log=$(journalctl "_SYSTEMD_INVOCATION_ID=$id" --no-pager -o cat 2>/dev/null || true)
  if [ "$bad" != - ] && grep -qE "$bad" <<<"$log"; then restore "$unit logged: $(grep -E "$bad" <<<"$log" | head -1)"; fi
  ok=1
  if [ "$gate" = - ]; then
    [ $((SECONDS - t0)) -ge 10 ] || ok=0
  else
    rest=$gate
    while [ -n "$rest" ]; do
      re=${rest%% && *}
      [ "$re" = "$rest" ] && rest= || rest=${rest#* && }
      grep -qE "$re" <<<"$log" || { ok=0; break; }
    done
  fi
  [ $ok = 1 ] && break
  [ $SECONDS -lt $end ] || restore "no sign of [$gate] in $secs s"
done
if [ "$wantenv" != - ]; then
  pid=$(systemctl show -p MainPID --value "$unit")
  for kv in $(tr "," " " <<<"$wantenv"); do
    tr "\0" "\n" < "/proc/$pid/environ" | grep -qxF "$kv" || restore "$unit does not run with ${kv%%=*} as staged"
  done
fi
if [ "$gate" != - ]; then
  rest=$gate
  while [ -n "$rest" ]; do
    re=${rest%% && *}
    [ "$re" = "$rest" ] && rest= || rest=${rest#* && }
    echo "GATE $(grep -oE "$re" <<<"$log" | tail -1)"
  done
fi
echo "OK $unit"
REMOTE

# restore-unit <unit> <stamp> <mode> <bin|-> <envfile|->: undo one apply.
IFS= read -r -d '' R_RESTORE_UNIT <<'REMOTE' || true
# zyn-rollout:restore-unit
set -u
unit=$1 stamp=$2 mode=$3 bin=$4 envfile=$5
systemctl stop "$unit" || true
if [ "$envfile" != - ] && [ -f "$envfile.bak-$stamp" ]; then cat "$envfile.bak-$stamp" > "$envfile"; echo "env $envfile restored"; fi
case $mode in
  inplace) [ -f "$bin.bak-$stamp" ] && install -m 755 "$bin.bak-$stamp" "$bin" && echo "binary $bin restored" ;;
  split) rm -f "/etc/systemd/system/$unit.service.d/zz-zyn-rollout.conf"; systemctl daemon-reload; echo "drop-in removed" ;;
esac
systemctl start "$unit" || true
sleep 5
systemctl is-active --quiet "$unit" && echo "RESTORED $unit" || { echo "RESTORE-INCOMPLETE $unit"; exit 1; }
REMOTE

# env-edit <env file> <stamp> [KEY=VALUE | -KEY ...]: change it in place (no
# restart). For ZYN_CUSTODY_LEDGER_INIT, which must not outlive the first start.
IFS= read -r -d '' R_ENV_EDIT <<'REMOTE' || true
# zyn-rollout:env-edit
set -eu
f=$1 stamp=$2; shift 2
cp -p "$f" "$f.bak-$stamp-edit"
for c in "$@"; do
  case "$c" in
    -*) k=${c#-}; grep -v "^$k=" "$f" > "$f.t" || true; cat "$f.t" > "$f"; rm -f "$f.t"; echo "UNSET $k" ;;
    *) echo "FAIL env-edit only unsets"; exit 1 ;;
  esac
done
REMOTE

# keygen <bin> <key file> [owner]: a key made once on this host (0600), by
# zyn-custodian (coordinator key) or zyn-standby (replica attest key); both
# have `keygen <file>` and `pubkey <file>`. Only the public half is printed.
IFS= read -r -d '' R_KEYGEN <<'REMOTE' || true
# zyn-rollout:keygen
set -eu
bin=$1 key=$2 owner=${3:-root}
[ -n "$owner" ] || owner=root
if [ ! -f "$key" ]; then
  "$bin" keygen "$key" >/dev/null
fi
chown "$owner" "$key"
chmod 600 "$key"
echo "PUB $("$bin" pubkey "$key")"
REMOTE

# custody-check <check bin> <unit> [--who|--all]: as the coordinator, with
# the unit running process environment (custody variables only).
IFS= read -r -d '' R_CUSTODY_CHECK <<'REMOTE' || true
# zyn-rollout:custody-check
set -u
bin=$1 unit=$2 mode=${3:-} override=${4:-}
pid=$(systemctl show -p MainPID --value "$unit")
[ "$pid" != 0 ] || { echo "FAIL $unit is not running"; exit 1; }
args=""
for v in ZYN_CUSTODIANS ZYN_CUSTODY_THRESHOLD ZYN_VAULT_PUBLIC ZYN_CUSTODY_CLIENT_KEY ZYN_CUSTODY_CHAIN; do
  val=$(tr "\0" "\n" < "/proc/$pid/environ" | sed -n "s/^$v=//p" | head -1)
  [ -n "$val" ] && args="$args $v=$val"
done
[ -n "$override" ] && args="$args ZYN_CUSTODIANS=$override"
env -i $args "$bin" $mode
REMOTE

# log-wait <unit> <secs> <regex> <bad regex>: wait for a line in this start's log.
IFS= read -r -d '' R_LOG_WAIT <<'REMOTE' || true
# zyn-rollout:log-wait
set -u
unit=$1 secs=$2 re=$3 bad=$4
id=$(systemctl show -p InvocationID --value "$unit")
end=$((SECONDS + secs))
while [ $SECONDS -lt $end ]; do
  log=$(journalctl "_SYSTEMD_INVOCATION_ID=$id" --no-pager -o cat 2>/dev/null || true)
  if [ "$bad" != - ] && grep -qE "$bad" <<<"$log"; then echo "FAIL $(grep -E "$bad" <<<"$log" | tail -1)"; exit 1; fi
  if grep -qE "$re" <<<"$log"; then echo "OK $(grep -E "$re" <<<"$log" | tail -1)"; exit 0; fi
  sleep 15
done
echo "FAIL no [$re] from $unit in $secs s"; exit 1
REMOTE

# scan-preflight <new zynscan> <unit>: the new ZynScan replays the journal on a
# spare port and must agree with the running node before anything is replaced.
IFS= read -r -d '' R_SCAN_PREFLIGHT <<'REMOTE' || true
# zyn-rollout:scan-preflight
set -u
bin=$1 unit=$2
env_args=$(systemctl show -p Environment --value "$unit")
ef=$(systemctl show -p EnvironmentFiles --value "$unit" | tr " " "\n" | grep "^/" | head -1)
(
  if [ -n "$ef" ]; then
    while IFS= read -r l; do case "$l" in ZYN_*=*) export "$l" ;; esac; done < "$ef"
  fi
  exec env $env_args ZYN_SCAN_LISTEN=127.0.0.1:18093 "$bin"
) > "$bin.log" 2>&1 < /dev/null &
pid=$!
trap "kill $pid 2>/dev/null" EXIT
end=$((SECONDS + 2400))
while [ $SECONDS -lt $end ]; do
  kill -0 $pid 2>/dev/null || { echo "FAIL the new ZynScan exited"; tail -5 "$bin.log"; exit 1; }
  if curl -s -m 10 127.0.0.1:18093/api/summary | python3 -c "import json,sys; sys.exit(0 if json.load(sys.stdin).get("agrees") is True else 1)" 2>/dev/null; then
    echo "OK the new ZynScan agrees with the node"; exit 0
  fi
  sleep 10
done
echo "FAIL the new ZynScan does not agree with the node"; tail -5 "$bin.log"; exit 1
REMOTE

# consts <activation-scan bin>: the activation constants the uploaded build carries.
IFS= read -r -d '' R_CONSTS <<'REMOTE' || true
# zyn-rollout:consts
set -eu
"$1" consts
REMOTE

# zcash-facts <zebra port> <data dir> <chain>: Zcash tip and the bridge cursor.
IFS= read -r -d '' R_ZCASH_FACTS <<'REMOTE' || true
# zyn-rollout:zcash-facts
set -u
port=$1 data=$2 chain=$3
tip=$(curl -s -m 15 -H content-type:application/json -d "{"jsonrpc":"2.0","id":1,"method":"getblockchaininfo","params":[]}" "127.0.0.1:$port" | python3 -c "import json,sys; print(json.load(sys.stdin)["result"]["blocks"])" 2>/dev/null || true)
echo "zcash_tip=$tip"
echo "bridge_cursor=$(tr -d "[:space:]" < "$data/chain-$chain.bridge" 2>/dev/null || true)"
REMOTE

IFS= read -r -d '' R_MKDIR_OWNED <<'REMOTE' || true
# zyn-rollout:mkdir-owned
set -eu
dir=$1 user=${2:-root}
[ -n "$user" ] || user=root
install -d -m 700 -o "$user" "$dir"
echo "OK $dir"
REMOTE

IFS= read -r -d '' R_CLEAN_STAGE <<'REMOTE' || true
# zyn-rollout:clean-stage
rm -rf "$1"
REMOTE

# mirror-file <port> <path> <secs>: the mirror serves a file (an attestation) within secs.
IFS= read -r -d '' R_MIRROR_FILE <<'REMOTE' || true
# zyn-rollout:mirror-file
set -u
port=$1 path=$2 secs=$3
end=$((SECONDS + secs))
while [ $SECONDS -lt $end ]; do
  [ "$(curl -s -m 10 -o /dev/null -w "%{http_code}" "127.0.0.1:$port/$path")" = 200 ] && { echo "OK the mirror serves $path"; exit 0; }
  sleep 20
done
echo "FAIL the mirror does not serve $path after $secs s"; exit 1
REMOTE
