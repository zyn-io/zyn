# shellcheck shell=bash
# shellcheck disable=SC2034  # sourced: the topology and the remote scripts are used by the scripts that source it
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
#   * a replace runs detached on the host, as a transient systemd unit
#     (systemd-run), so neither a dropped ssh session nor wsl.exe returning
#     can stop it: the host finishes or restores by itself;
#   * a gate on a log reads only the lines written after the action it gates:
#     the host's clock is read just before the action (host-now) and the gate
#     reads `journalctl --since @<that>` (or the new invocation's own lines);
#   * remote loops count time with `date +%s`, never $SECONDS, and quote the
#     python and JSON they carry in single quotes.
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
state_epoch() { # <line>: when it was written, in Unix seconds (0 if unreadable)
  local t
  t=$(awk '{print $1}' <<<"$1")
  date -u -j -f %Y-%m-%dT%H:%M:%SZ "$t" +%s 2>/dev/null || date -u -d "$t" +%s 2>/dev/null || echo 0
}
state_age_secs() { # <line>: seconds since it was written
  echo $(( $(date -u +%s) - $(state_epoch "$1") ))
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
allowed=" ZYN_DATA_DIR ZYN_CHAIN_ID ZYN_EPOCH_SECS ZYN_MAX_IO ZYN_CUSTODY_SHARE ZYN_CUSTODY_LISTEN ZYN_CUSTODY_CHAIN ZYN_CUSTODY_POLICY ZYN_CUSTODY_BLIND ZYN_CUSTODY_VAULT_FVK ZYN_CUSTODY_CLIENT_KEY ZYN_CUSTODIANS ZYN_CUSTODY_THRESHOLD ZYN_VAULT_PUBLIC ZYN_CUSTODY_SPEND_OPS ZYN_CUSTODY_MAX_TX_ZAT ZYN_FENCE_KEYS ZYN_FENCE_LEASE_SECS ZYN_REPLICA_DIR ZYN_SCAN_DATA ZYN_CUSTODY_COORDINATORS ZYN_ZEBRA_HOST ZYN_ZEBRA_PORT ZYN_NETWORK ZYN_LISTEN ZYN_CUSTODY_LEDGER_INIT ZYN_CUSTODY_SOLANA_SHARE ZYN_CUSTODY_BITCOIN_SHARE ZYN_CUSTODY_TREASURY_SHARE ZYN_CUSTODY_REPLICA_KEYS ZYN_CUSTODY_REPLICA_QUORUM ZYN_REPLICA_ATTEST_KEY ZYN_CUSTODY_ZEBRA ZYN_TREASURY_POLICY ZYN_FENCE_TERM ZYN_EXIT_REVEALS ZYN_ZEBRA_REVEALS ZYN_CUSTODY_EXIT_SIGNERS ZYN_FENCE_LEASE_SECS ZYN_FENCE_KEYS ZYN_ANCHOR_IDLE_SECS "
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
# The unsafe overrides, by name: whether the process runs with one, and which
# env file sets one (unsafe.<NAME>=running|<file>). Never their values.
for n in ZYN_CUSTODY_UNSAFE_BLIND_MAINNET ZYN_CUSTODY_UNSAFE_BLIND_TREASURY_MAINNET ZYN_CUSTODY_UNSAFE_BLIND_SOL_BTC_MAINNET ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA; do
  if [ "$pid" != 0 ] && [ -r "/proc/$pid/environ" ] && tr "\0" "\n" < "/proc/$pid/environ" | grep -q "^$n="; then echo "unsafe.$n=running"; fi
  for f in $ef; do grep -q "^$n=" "$f" 2>/dev/null && echo "unsafe.$n=$f"; done
done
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
  # Only a data directory's size is needed (room for its backup); never / (a du of a whole disk).
  [ "$p" = / ] || echo "used_kb.$p=$(du -sk "$p" 2>/dev/null | cut -f1)"
done
REMOTE

# host-now: the host's clock, read just before an action that a log gate
# follows. It waits one second, so every line the action makes is at or after
# the time it prints, and no line from before it is.
IFS= read -r -d '' R_HOST_NOW <<'REMOTE' || true
# zyn-rollout:host-now
set -u
t=$(date +%s)
sleep 1
echo "now=$((t + 1))"
REMOTE

# seq-health <unit> <rpc port> <data dir> <chain> [since]: the node is healthy.
# With since (a host-now time) it must have sealed after it, else in 15 min.
IFS= read -r -d '' R_SEQ_HEALTH <<'REMOTE' || true
# zyn-rollout:seq-health
set -u
unit=$1 port=$2 data=$3 chain=$4 since=${5:--}
systemctl is-active --quiet "$unit" || { echo "FAIL $unit is not active"; exit 1; }
[ ! -e "$data/chain-$chain.halted" ] || { echo "FAIL $data/chain-$chain.halted exists: the node halted on purpose; find out why first"; exit 1; }
if [ "$since" = - ]; then w="-15 min"; else w="@$since"; fi
journalctl -u "$unit" --since "$w" --no-pager -o cat | grep -q "sealed epoch" || { echo "FAIL $unit has not sealed since $w"; exit 1; }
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
end=$(( $(date +%s) + secs ))
while :; do
  systemctl is-active --quiet "$unit" || { echo "FAIL $unit is not active"; exit 1; }
  if curl -s -m 10 "127.0.0.1:$port/api/summary" | python3 -c 'import json,sys; sys.exit(0 if json.load(sys.stdin).get("agrees") is True else 1)' 2>/dev/null; then
    echo "OK $unit agrees: true"; exit 0
  fi
  [ "$(date +%s)" -lt "$end" ] || break
  sleep 10
done
echo "FAIL $unit does not report agrees: true after $secs s"; exit 1
REMOTE

# replica-gate <unit> <target epoch> <secs> [since]: verified through it,
# never DISAGREES. With since (a host-now time before the replica's restart)
# only lines after it count; without, the running invocation's.
IFS= read -r -d '' R_REPLICA_GATE <<'REMOTE' || true
# zyn-rollout:replica-gate
set -u
unit=$1 target=$2 secs=$3 since=${4:--}
id=$(systemctl show -p InvocationID --value "$unit")
end=$(( $(date +%s) + secs ))
while :; do
  systemctl is-active --quiet "$unit" || { echo "FAIL $unit is not active"; exit 1; }
  if [ "$since" != - ]; then
    log=$(journalctl -u "$unit" --since "@$since" --no-pager -o cat) || { echo "FAIL cannot read the journal of $unit"; exit 1; }
  elif [ -n "$id" ]; then
    log=$(journalctl "_SYSTEMD_INVOCATION_ID=$id" --no-pager -o cat) || { echo "FAIL cannot read the journal of $unit"; exit 1; }
  else
    echo "FAIL $unit has no invocation id to read its log by"; exit 1
  fi
  if grep -qF DISAGREES <<<"$log"; then grep -F DISAGREES <<<"$log" | tail -3; echo "FAIL $unit DISAGREES"; exit 1; fi
  n=$(grep -oE "verified through epoch [0-9]+" <<<"$log" | tail -1 | grep -oE "[0-9]+$" || true)
  if [ -n "$n" ] && [ "$n" -ge "$target" ]; then echo "OK $unit verified through epoch $n"; exit 0; fi
  [ "$(date +%s)" -lt "$end" ] || break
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
# Never a key share (share-*.bin): each has its own offline paper backup, and a
# copy here would outlive the share's destruction when a vault is retired. The
# policy files, public.bin and viewing.hex are kept (docs/ROLLOUT-INFRA.md
# says when to delete these tarballs).
IFS= read -r -d '' R_BACKUP <<'REMOTE' || true
# zyn-rollout:backup
set -eu
name=$1; shift
out=/root/zyn-rollout-backup-$name.tgz
[ ! -e "$out" ] || { echo "EXISTS $out $(sha256sum "$out" | cut -d" " -f1)"; exit 0; }
umask 077
paths=""
# unit:<name> is that unit's own file (a unit like zynscan keeps its env there).
for p in "$@"; do
  case $p in unit:*) p=$(systemctl show -p FragmentPath --value "${p#unit:}" 2>/dev/null || true) ;; esac
  [ -n "$p" ] && [ -e "$p" ] && paths="$paths $p"
done
[ -n "$paths" ] || { echo "FAIL nothing to back up for $name"; exit 1; }
# The journal is on every mirror and is large: the state beside it is what matters.
# A live sequencer writes its files while they are read. Each is written whole
# and renamed into place, so what is read is one whole version of it: tar's
# status 1 ("file changed as we read it") is that, and is no failure. Any
# other status is, and leaves no partial archive behind.
rc=0 quiet=""
tar --version 2>/dev/null | grep -q "GNU tar" && quiet=--warning=no-file-changed
tar czf "$out" $quiet --exclude="*/journal/*" --exclude="*/mainnet-da/*" --exclude="share-*.bin" $paths || rc=$?
if [ "$rc" -gt 1 ]; then rm -f "$out"; echo "FAIL tar status $rc for $name"; exit 1; fi
if tar tzf "$out" | grep -qE "(^|/)share-[^/]*\.bin$"; then rm -f "$out"; echo "FAIL a key share got into $out; removed"; exit 1; fi
echo "BACKUP $out $(sha256sum "$out" | cut -d" " -f1)"
REMOTE

# env-stage <env file> <stamp> [KEY=VALUE | -KEY ...]: write <file>.new-<stamp>
# with the changes, owner and mode kept. Prints what changes. Values are ours
# and not secret; nothing already in the file is printed.
# The unsafe overrides: the treasury and SOL/BTC ones are refused, set or
# found. ZYN_CUSTODY_UNSAFE_BLIND_MAINNET only as the observe week needs it:
# set to its exact value together with ZYN_CUSTODY_POLICY=observe, or found in
# a file this change keeps in observe or takes it out of.
IFS= read -r -d '' R_ENV_STAGE <<'REMOTE' || true
# zyn-rollout:env-stage
set -eu
f=$1 stamp=$2; shift 2
[ -f "$f" ] || { echo "FAIL no env file $f"; exit 1; }
observe=0 unblind=0
for c in "$@"; do
  case "$c" in ZYN_CUSTODY_POLICY=observe) observe=1 ;; -ZYN_CUSTODY_UNSAFE_BLIND_MAINNET) unblind=1 ;; esac
done
if grep -qE "^ZYN_CUSTODY_UNSAFE_BLIND_(TREASURY_MAINNET|SOL_BTC_MAINNET)=" "$f"; then
  echo "FAIL $f sets $(grep -oE "^ZYN_CUSTODY_UNSAFE_BLIND_[A-Z_]+" "$f" | head -1); this rollout never runs a mainnet share blind. Remove it by hand."; exit 1
fi
if grep -qE "^ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=" "$f" && [ $observe = 0 ] && [ $unblind = 0 ]; then
  echo "FAIL $f sets ZYN_CUSTODY_UNSAFE_BLIND_MAINNET outside the observe week; remove it by hand (or run phase 2e, which takes it out)."; exit 1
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
  case "$op:$k" in
    unset:*) ;;
    set:ZYN_CUSTODY_UNSAFE_BLIND_MAINNET)
      [ "$v" = yes-sign-anything-the-coordinator-sends ] && [ $observe = 1 ] || { echo "FAIL refusing to set $k (only to its exact value, with ZYN_CUSTODY_POLICY=observe)"; rm -f "$new"; exit 1; } ;;
    set:ZYN_CUSTODY_UNSAFE_BLIND_*) echo "FAIL refusing to set $k"; rm -f "$new"; exit 1 ;;
  esac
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
# Runs detached, as a transient unit (apply-start). Stops the unit, puts in
# the env file and the binary, starts it and waits for the gate. On any
# failure it puts the old ones back and starts the unit again. The gate is
# "-" (active for 10 s) or regexes joined by " && ", each of which must match
# this start's log (its own invocation, from the second it was started).
# wantenv is the KEY=VALUE lines the new process must run with, one per line
# (a value may hold commas), or "-".
# A binary another unit also runs is never replaced in place: the new one is
# installed beside it and only this unit is pointed at it (a drop-in).
# Every file is replaced by a rename, and marked for the restore before it is
# touched, so a full disk or a failed write leaves the old one or puts it back.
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
  whole=1
  if [ $env_done = 1 ]; then
    { cp -p "$envfile.bak-$stamp" "$envfile.r-$stamp" && mv -f "$envfile.r-$stamp" "$envfile"; } || { echo "RESTORE of $envfile FAILED"; whole=0; }
  fi
  case $bin_done in
    inplace) { install -m 755 "$bin.bak-$stamp" "$bin.r-$stamp" && mv -f "$bin.r-$stamp" "$bin"; } || { echo "RESTORE of $bin FAILED"; whole=0; } ;;
    split) rm -f "$dropin" "$dropin.t-$stamp"; systemctl daemon-reload ;;
  esac
  systemctl start "$unit" || true
  sleep 5
  if [ $whole = 1 ] && systemctl is-active --quiet "$unit"; then echo "RESTORED $unit runs its previous binary and env"; else echo "RESTORE-INCOMPLETE $unit: journalctl -u $unit"; fi
  exit 1
}
if [ "$envfile" != - ]; then
  cp -p "$envfile" "$envfile.bak-$stamp" || restore "cannot back up $envfile"
  echo "BACKUP $envfile.bak-$stamp"
  env_done=1
  { chmod 600 "$envnew" && mv -f "$envnew" "$envfile"; } || restore "cannot write $envfile"
fi
case $mode in
  inplace)
    cp -p "$bin" "$bin.bak-$stamp" || restore "cannot back up $bin"
    echo "BACKUP $bin.bak-$stamp"
    bin_done=inplace
    { install -m 755 "$staged" "$bin.new-$stamp" && mv -f "$bin.new-$stamp" "$bin"; } || { rm -f "$bin.new-$stamp"; restore "cannot install $bin"; }
    [ "$(sha256sum "$bin" | cut -d" " -f1)" = "$want" ] || restore "$bin is not the binary that was sent after the install" ;;
  split)
    side=$bin-$stamp
    bin_done=split
    install -m 755 "$staged" "$side" || restore "cannot install $side"
    line=$(systemctl cat "$unit" | grep -E "^ExecStart=" | tail -1)
    grep -qF "$bin" <<<"$line" || restore "cannot find $bin in the ExecStart of $unit"
    mkdir -p "$(dirname "$dropin")" || restore "cannot make $(dirname "$dropin")"
    { printf "[Service]\nExecStart=\nExecStart=%s\n" "${line#ExecStart=}" | sed "s#$bin#$side#" > "$dropin.t-$stamp" && mv -f "$dropin.t-$stamp" "$dropin"; } || restore "cannot write $dropin"
    systemctl daemon-reload
    systemctl show -p ExecStart --value "$unit" | grep -qF "path=$side " || restore "the drop-in did not take"
    echo "SPLIT $unit now runs $side; $bin stays for:$others" ;;
esac
t0=$(date +%s)
sleep 1
t0=$((t0 + 1))
systemctl start "$unit" || restore "systemctl start $unit failed"
id=$(systemctl show -p InvocationID --value "$unit")
end=$((t0 + secs))
while :; do
  sleep 3
  systemctl is-active --quiet "$unit" || restore "$unit stopped"
  if [ -n "$id" ]; then
    log=$(journalctl "_SYSTEMD_INVOCATION_ID=$id" --since "@$t0" --no-pager -o cat 2>/dev/null) || log=""
  else
    log=$(journalctl -u "$unit" --since "@$t0" --no-pager -o cat 2>/dev/null) || log=""
  fi
  if [ "$bad" != - ] && grep -qE "$bad" <<<"$log"; then restore "$unit logged: $(grep -E "$bad" <<<"$log" | head -1)"; fi
  ok=1
  if [ "$gate" = - ]; then
    [ $(( $(date +%s) - t0 )) -ge 10 ] || ok=0
  else
    rest=$gate
    while [ -n "$rest" ]; do
      re=${rest%% && *}
      [ "$re" = "$rest" ] && rest= || rest=${rest#* && }
      grep -qE "$re" <<<"$log" || { ok=0; break; }
    done
  fi
  [ $ok = 1 ] && break
  [ "$(date +%s)" -lt "$end" ] || restore "no sign of [$gate] in $secs s"
done
if [ "$wantenv" != - ]; then
  pid=$(systemctl show -p MainPID --value "$unit")
  [ -r "/proc/$pid/environ" ] || restore "cannot read the environment $unit runs with"
  while IFS= read -r kv; do
    [ -n "$kv" ] || continue
    tr "\0" "\n" < "/proc/$pid/environ" | grep -qxF -- "$kv" || restore "$unit does not run with ${kv%%=*} as staged"
  done <<<"$wantenv"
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

# apply-poll <script> <transient unit>: WAIT while the apply runs; then its
# result (RC <n> and its log); LOST when the unit ended and left no result.
IFS= read -r -d '' R_APPLY_POLL <<'REMOTE' || true
# zyn-rollout:apply-poll
set -u
script=$1 name=$2
st=$(systemctl is-active "$name" 2>/dev/null || true)
case $st in active|activating|deactivating|reloading) echo WAIT; exit 0 ;; esac
if [ -f "$script.rc" ]; then
  echo "RC $(cat "$script.rc")"
  cat "$script.log" 2>/dev/null
  rm -f "$script" "$script.run" "$script.rc" "$script.log"
else
  echo "LOST $name ended and left no result ($st)"
  cat "$script.log" 2>/dev/null
fi
REMOTE

# restore-unit <unit> <stamp> <mode> <bin|-> <envfile|->: undo one apply,
# whatever it got to: the env file and the binary from their .bak-<stamp> when
# this stamp made one, and this stamp's drop-in when there is one.
IFS= read -r -d '' R_RESTORE_UNIT <<'REMOTE' || true
# zyn-rollout:restore-unit
set -u
unit=$1 stamp=$2 mode=$3 bin=$4 envfile=$5
dropin=/etc/systemd/system/$unit.service.d/zz-zyn-rollout.conf
systemctl stop "$unit" || true
whole=1
if [ "$envfile" != - ] && [ -f "$envfile.bak-$stamp" ]; then
  if cp -p "$envfile.bak-$stamp" "$envfile.r-$stamp" && mv -f "$envfile.r-$stamp" "$envfile"; then echo "env $envfile restored"; else echo "env $envfile NOT restored"; whole=0; fi
fi
if [ "$bin" != - ] && [ -f "$bin.bak-$stamp" ]; then
  if install -m 755 "$bin.bak-$stamp" "$bin.r-$stamp" && mv -f "$bin.r-$stamp" "$bin"; then echo "binary $bin restored"; else echo "binary $bin NOT restored"; whole=0; fi
fi
if [ "$bin" != - ] && [ -f "$dropin" ] && grep -qF "$bin-$stamp" "$dropin"; then
  rm -f "$dropin"; systemctl daemon-reload; echo "drop-in removed"
fi
systemctl start "$unit" || true
sleep 5
if [ $whole = 1 ] && systemctl is-active --quiet "$unit"; then echo "RESTORED $unit ($mode)"; else echo "RESTORE-INCOMPLETE $unit"; exit 1; fi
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

# custody-check <check bin> <unit> [--who|--all|-] [entries] [threshold]: as
# the coordinator, with the unit's running process environment (custody
# variables only). Entries and threshold replace the unit's ZYN_CUSTODIANS and
# ZYN_CUSTODY_THRESHOLD (one custodian at a time: one entry, threshold 1).
# Round one only: nothing is signed. It prints the host's clock before and
# after (T0=, T1=): each custodian asked logs one "signing a blind request"
# line in that window, which phase 2e does not count against it.
IFS= read -r -d '' R_CUSTODY_CHECK <<'REMOTE' || true
# zyn-rollout:custody-check
set -u
bin=$1 unit=$2 mode=${3:--} override=${4:-} thr=${5:-}
[ "$mode" != - ] || mode=""
pid=$(systemctl show -p MainPID --value "$unit")
[ -n "$pid" ] && [ "$pid" != 0 ] || { echo "FAIL $unit is not running"; exit 1; }
args=""
for v in ZYN_CUSTODIANS ZYN_CUSTODY_THRESHOLD ZYN_VAULT_PUBLIC ZYN_CUSTODY_CLIENT_KEY ZYN_CUSTODY_CHAIN; do
  val=$(tr "\0" "\n" < "/proc/$pid/environ" | sed -n "s/^$v=//p" | head -1)
  [ -n "$val" ] && args="$args $v=$val"
done
[ -n "$override" ] && args="$args ZYN_CUSTODIANS=$override"
[ -n "$thr" ] && args="$args ZYN_CUSTODY_THRESHOLD=$thr"
echo "T0=$(date +%s)"
env -i $args "$bin" $mode
rc=$?
echo "T1=$(date +%s)"
exit $rc
REMOTE

# log-wait <unit> <since|-> <secs> <regex> <bad regex|->: wait for a line.
# since is a host-now time taken before the action this gates: only lines
# after it count. "-" reads the running invocation (a check of how a unit
# already runs, gating no action). A bad line fails at once.
IFS= read -r -d '' R_LOG_WAIT <<'REMOTE' || true
# zyn-rollout:log-wait
set -u
unit=$1 since=$2 secs=$3 re=$4 bad=$5
if [ "$since" = - ]; then
  id=$(systemctl show -p InvocationID --value "$unit")
  [ -n "$id" ] || { echo "FAIL $unit is not running"; exit 1; }
fi
end=$(( $(date +%s) + secs ))
while :; do
  if [ "$since" = - ]; then
    log=$(journalctl "_SYSTEMD_INVOCATION_ID=$id" --no-pager -o cat 2>/dev/null) || { echo "FAIL cannot read the journal of $unit"; exit 1; }
  else
    log=$(journalctl -u "$unit" --since "@$since" --no-pager -o cat 2>/dev/null) || { echo "FAIL cannot read the journal of $unit"; exit 1; }
  fi
  if [ "$bad" != - ] && grep -qE "$bad" <<<"$log"; then echo "FAIL $(grep -E "$bad" <<<"$log" | head -1)"; exit 1; fi
  if grep -qE "$re" <<<"$log"; then echo "OK $(grep -E "$re" <<<"$log" | tail -1)"; exit 0; fi
  [ "$(date +%s)" -lt "$end" ] || break
  sleep 15
done
echo "FAIL no [$re] from $unit in $secs s"; exit 1
REMOTE

# anchor-wait <unit> <since> <after epoch> <secs> <bad regex|-> [unit]: the first
# anchor for an epoch past <after> that the coordinator's running invocation
# (with "unit": any of its invocations) broadcast after <since> (a host-now time). A bad line in the same lines
# fails at once. Exit 0 "OK epoch=<n> <line>", 1 "FAIL ...", 3 "NONE ..."
# (no anchor in time).
IFS= read -r -d '' R_ANCHOR_WAIT <<'REMOTE' || true
# zyn-rollout:anchor-wait
set -u
unit=$1 since=$2 after=$3 secs=$4 bad=$5 scope=${6:-inv}
end=$(( $(date +%s) + secs ))
while :; do
  if [ "$scope" = unit ]; then
    log=$(journalctl -u "$unit" --since "@$since" --no-pager -o cat 2>/dev/null) || { echo "FAIL cannot read the journal of $unit"; exit 1; }
  else
    id=$(systemctl show -p InvocationID --value "$unit")
    [ -n "$id" ] || { echo "FAIL $unit is not running"; exit 1; }
    log=$(journalctl "_SYSTEMD_INVOCATION_ID=$id" --since "@$since" --no-pager -o cat 2>/dev/null) || { echo "FAIL cannot read the journal of $unit"; exit 1; }
  fi
  if [ "$bad" != - ] && grep -qE "$bad" <<<"$log"; then echo "FAIL $(grep -E "$bad" <<<"$log" | head -1)"; exit 1; fi
  e=$(sed -n 's/.*anchor for epoch \([0-9][0-9]*\) (root [0-9a-f]*) broadcast as .*/\1/p' <<<"$log" | awk -v a="$after" '$1 + 0 > a + 0 && (m == "" || $1 + 0 < m + 0) { m = $1 } END { if (m != "") print m }')
  if [ -n "$e" ]; then echo "OK epoch=$e $(grep -E "anchor for epoch $e \(root" <<<"$log" | head -1)"; exit 0; fi
  [ "$(date +%s)" -lt "$end" ] || break
  sleep 15
done
echo "NONE no anchor past epoch $after from $unit in $secs s"; exit 3
REMOTE

# custodian-log <unit> <since> <blind since> <windows|-> <start re> <signed re>
#   <would re> <refused re> <blind re>: what a custodian logged after <since>
# (host-now times), as counts. Refusals and blind signings before <blind
# since> (phase 2's window, while the old coordinator still asked) are not
# counted, nor blind signings within 60 s of a window "<t0>-<t1>[,...]" (this
# rollout's own round-one checks). journal=error when the journal cannot be read: the caller
# takes that, and anything it cannot see, as unknown, never as clean.
IFS= read -r -d '' R_CUSTODIAN_LOG <<'REMOTE' || true
# zyn-rollout:custodian-log
set -u
set -o pipefail
unit=$1 since=$2 bs=$3 win=$4 sre=$5 gre=$6 wre=$7 rre=$8 bre=$9
[ "$win" != - ] || win=""
echo "now=$(date +%s)"
out=$(journalctl -u "$unit" --since "@$since" --no-pager -o short-unix 2>/dev/null | awk -v bs="$bs" -v win="$win" -v sre="$sre" -v gre="$gre" -v wre="$wre" -v rre="$rre" -v bre="$bre" '
  BEGIN { n = split(win, w, ","); starts = obs = enf = other = signed = would = refused = blind = 0; oldest = ""; last = "" }
  /^-- / { next }
  { ts = int($1); m = $0; sub(/^[^ ]+ [^ ]+ [^ ]+ /, "", m) }
  m ~ sre { starts++; if (oldest == "") oldest = ts
            if (m ~ /spend policy enforce/) { enf++; last = "enforce" } else if (m ~ /spend policy observe/) { obs++; last = "observe" } else { other++; last = "other" } }
  m ~ gre { signed++ }
  m ~ wre { would++; if (wl == "") wl = m }
  m ~ rre { if (ts >= bs + 0) { refused++; if (rl == "") rl = m } }
  m ~ bre { if (ts >= bs + 0) { ex = 0; for (i = 1; i <= n; i++) { split(w[i], ab, "-"); if (ts >= ab[1] - 60 && ts <= ab[2] + 60) ex = 1 }
            if (!ex) { blind++; if (bl == "") bl = m } } }
  END { printf "starts=%d\nobserve_starts=%d\nenforce_starts=%d\nother_starts=%d\noldest_start=%s\nlast_start=%s\nsigned=%d\nwould=%d\nrefused=%d\nblind=%d\n", starts, obs, enf, other, oldest, last, signed, would, refused, blind
        if (wl != "") print "would_line=" substr(wl, 1, 160)
        if (rl != "") print "refused_line=" substr(rl, 1, 160)
        if (bl != "") print "blind_line=" substr(bl, 1, 160) }') || { echo "journal=error"; exit 0; }
echo "journal=ok"
printf '%s\n' "$out"
REMOTE

# scan-preflight <new zynscan> <unit>: the new ZynScan replays the journal on a
# spare port and must agree with the running node before anything is replaced.
# It runs as a transient unit with the unit's own environment, in systemd's
# order (Environment=, then each EnvironmentFile=, a later one winning), and
# last a file of its own that moves it to 127.0.0.1:18093.
IFS= read -r -d '' R_SCAN_PREFLIGHT <<'REMOTE' || true
# zyn-rollout:scan-preflight
set -u
bin=$1 unit=$2
name=zyn-rollout-scan-preflight
port=18093
[ -n "$(systemctl show -p FragmentPath --value "$unit")" ] || { echo "FAIL no unit $unit"; exit 1; }
if ss -Hltn 2>/dev/null | awk "{print \$4}" | grep -qE "[:.]$port\$"; then echo "FAIL port $port is taken; nothing was started"; exit 1; fi
st=$(systemctl is-active "$name" 2>/dev/null || true)
case $st in active|activating) echo "FAIL $name is already running"; exit 1 ;; esac
env_args=$(systemctl show -p Environment --value "$unit")
user=$(systemctl show -p User --value "$unit")
# Outside /root (mode 700), so the unit's own user can run it: the binary and
# the one setting of its own (not a secret).
dir=/run/zyn-rollout-preflight
rm -rf "$dir"
install -d -m 755 "$dir" && install -m 755 "$bin" "$dir/zynscan" || { echo "FAIL cannot stage the new ZynScan in $dir"; exit 1; }
printf "ZYN_SCAN_LISTEN=127.0.0.1:%s\n" "$port" > "$dir/listen.env"
props=()
[ -z "$env_args" ] || props+=(-p "Environment=$env_args")
for f in $(systemctl show -p EnvironmentFiles --value "$unit" | tr " " "\n" | grep "^/"); do props+=(-p "EnvironmentFile=$f"); done
props+=(-p "EnvironmentFile=$dir/listen.env")
[ -z "$user" ] || props+=(-p "User=$user")
trap 'systemctl stop "$name" 2>/dev/null || true; rm -rf "$dir"' EXIT
systemd-run --unit="$name" --collect --quiet "${props[@]}" "$dir/zynscan" || { echo "FAIL systemd-run did not start the new ZynScan"; exit 1; }
end=$(( $(date +%s) + 2400 ))
while :; do
  systemctl is-active --quiet "$name" || { echo "FAIL the new ZynScan exited"; journalctl -u "$name" -n 5 --no-pager -o cat 2>/dev/null; exit 1; }
  if curl -s -m 10 "127.0.0.1:$port/api/summary" | python3 -c 'import json,sys; sys.exit(0 if json.load(sys.stdin).get("agrees") is True else 1)' 2>/dev/null; then
    echo "OK the new ZynScan agrees with the node"; exit 0
  fi
  [ "$(date +%s)" -lt "$end" ] || break
  sleep 10
done
echo "FAIL the new ZynScan does not agree with the node"; journalctl -u "$name" -n 5 --no-pager -o cat 2>/dev/null; exit 1
REMOTE

# consts <activation-scan bin>: the activation constants the uploaded build carries.
IFS= read -r -d '' R_CONSTS <<'REMOTE' || true
# zyn-rollout:consts
set -eu
"$1" consts
REMOTE

# zcash-facts <zebra port> <data dir> <chain>: the Zcash tip (empty when Zebra
# does not answer) and the bridge cursor ("absent" when the node has no
# cursor file, empty when it cannot be read).
IFS= read -r -d '' R_ZCASH_FACTS <<'REMOTE' || true
# zyn-rollout:zcash-facts
set -u
port=$1 data=$2 chain=$3
tip=$(curl -s -m 15 -H content-type:application/json -d '{"jsonrpc":"2.0","id":1,"method":"getblockchaininfo","params":[]}' "127.0.0.1:$port" | python3 -c 'import json,sys; print(int(json.load(sys.stdin)["result"]["blocks"]))' 2>/dev/null || true)
echo "zcash_tip=$tip"
f=$data/chain-$chain.bridge
if [ ! -e "$f" ]; then echo "bridge_cursor=absent"; else echo "bridge_cursor=$(tr -d "[:space:]" < "$f" 2>/dev/null || true)"; fi
REMOTE

IFS= read -r -d '' R_MKDIR_OWNED <<'REMOTE' || true
# zyn-rollout:mkdir-owned
set -eu
dir=$1 user=${2:-root} unit=${3:-}
[ -n "$user" ] || user=root
install -d -m 700 -o "$user" "$dir"
# A unit under ProtectSystem=strict (the testnet replica, 21 Nov 2026) sees
# everything outside its ReadWritePaths read-only: name the new directory there.
if [ -n "$unit" ]; then
  d=/etc/systemd/system/$unit.service.d
  install -d -m 755 "$d"
  printf '[Service]\nReadWritePaths=%s\n' "$dir" > "$d/zyn-rollout-writable.conf"
  systemctl daemon-reload
  echo "OK $unit may write $dir"
fi
echo "OK $dir"
REMOTE

# env-adopt <unit>: a unit that sets its env only with Environment= lines (the
# testnet custodians, 21 Nov 2026) gets them moved into /etc/zyn/<unit>.env,
# read through a drop-in that clears the inline lines. The unit starts with the
# same env as before, now from a file the rollout can stage, back up and restore.
IFS= read -r -d '' R_ENV_ADOPT <<'REMOTE' || true
# zyn-rollout:env-adopt
set -euf
unit=$1
f=/etc/zyn/$unit.env
ef=$(systemctl show -p EnvironmentFiles --value "$unit" | tr " " "\n" | grep "^/" | grep -v "/etc/zyn/alerts.env" || true)
[ -z "$ef" ] || { echo "UNCHANGED $unit already reads $ef"; exit 0; }
[ ! -e "$f" ] || { echo "FAIL $f exists but $unit does not read it; look at it by hand"; exit 1; }
before=$(systemctl show -p Environment --value "$unit")
# systemctl prints Environment= as space-separated KEY=VALUE words and quotes a
# value with a space in it: those are left to a person.
case "$before" in *\"*|*\'*|*\\*) echo "FAIL $unit has a quoted Environment= value; move it into $f by hand"; exit 1 ;; esac
install -d -m 755 /etc/zyn
umask 077
: > "$f.t"
for kv in $before; do
  printf "%s" "$kv" | grep -qE "^[A-Za-z_][A-Za-z0-9_]*=" || { rm -f "$f.t"; echo "FAIL $unit: '$(printf "%s" "$kv" | cut -c1-40)' is not KEY=VALUE"; exit 1; }
  printf "%s\n" "$kv" >> "$f.t"
done
chmod 600 "$f.t" && mv -f "$f.t" "$f"
d=/etc/systemd/system/$unit.service.d
install -d -m 755 "$d"
printf '[Service]\n# ops/infra-rollout.sh: the Environment= lines of this unit now live in %s\nEnvironment=\nEnvironmentFile=%s\n' "$f" "$f" > "$d/zyn-rollout-envfile.conf"
systemctl daemon-reload
now=$(systemctl show -p EnvironmentFiles --value "$unit" | tr " " "\n" | grep "^/" | grep -v "/etc/zyn/alerts.env" || true)
[ "$now" = "$f" ] || { echo "FAIL $unit reads '$now' after the drop-in, not $f"; exit 1; }
[ -z "$(systemctl show -p Environment --value "$unit")" ] || { echo "FAIL $unit still has Environment= lines after the drop-in"; exit 1; }
[ "$(printf "%s\n" $before)" = "$(cat "$f")" ] || { echo "FAIL $f does not hold the Environment= lines of $unit"; exit 1; }
echo "OK $unit reads $f ($(wc -l < "$f" | tr -d " ") line(s), the same env)"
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
end=$(( $(date +%s) + secs ))
while :; do
  [ "$(curl -s -m 10 -o /dev/null -w "%{http_code}" "127.0.0.1:$port/$path")" = 200 ] && { echo "OK the mirror serves $path"; exit 0; }
  [ "$(date +%s)" -lt "$end" ] || break
  sleep 20
done
echo "FAIL the mirror does not serve $path after $secs s"; exit 1
REMOTE

# detach-start <name>: a transient unit that writes /root/.<name> after 15 s.
# detach-check <name>, from a NEW ssh session: the file appears, so a unit
# started from a session that has ended (ssh gone, wsl.exe returned) runs to
# its end. That is what the detached apply relies on.
IFS= read -r -d '' R_DETACH_START <<'REMOTE' || true
# zyn-rollout:detach-start
set -eu
command -v systemd-run >/dev/null || { echo "FAIL no systemd-run on this host"; exit 1; }
rm -f "/root/.$1"
systemd-run --unit="$1" --collect --quiet /bin/sh -c "sleep 15; echo ok > /root/.$1"
echo "STARTED $1"
REMOTE
IFS= read -r -d '' R_DETACH_CHECK <<'REMOTE' || true
# zyn-rollout:detach-check
set -u
end=$(( $(date +%s) + 90 ))
while :; do
  if [ -f "/root/.$1" ]; then rm -f "/root/.$1"; echo "OK a unit started from an ended session ran to its end"; exit 0; fi
  [ "$(date +%s)" -lt "$end" ] || break
  sleep 5
done
echo "FAIL $1 did not finish after its session ended"; exit 1
REMOTE

# blind-watch-on <unit>: while the unit's env file sets
# ZYN_CUSTODY_UNSAFE_BLIND_MAINNET (the observe week on 26460), an hourly
# timer says so in the journal and through zyn-alertctl once alerts are in
# (phase 4). It switches itself off once the line is gone. Survives reboots.
IFS= read -r -d '' R_BLIND_WATCH_ON <<'REMOTE' || true
# zyn-rollout:blind-watch-on
set -eu
u=$1
install -d -m 755 /usr/local/sbin /etc/systemd/system
cat > /usr/local/sbin/zyn-blind-watch.t <<'ZYNWATCH'
#!/bin/sh
# zyn-blind-watch <unit> (ops/infra-rollout.sh phase 2, mainnet).
u=$1
f=$(systemctl show -p EnvironmentFiles --value "$u" | tr " " "\n" | grep "^/" | grep -v "/etc/zyn/alerts.env" | head -1)
if [ -n "$f" ] && grep -q "^ZYN_CUSTODY_UNSAFE_BLIND_MAINNET=" "$f"; then
  m="ZYN_CUSTODY_UNSAFE_BLIND_MAINNET is set on $u (the observe week): it signs what its policy would refuse. ops/infra-rollout.sh 2e mainnet takes it out"
  echo "zyn-blind-watch: ALERT $m"
  if [ -x /usr/local/bin/zyn-alertctl ]; then /usr/local/bin/zyn-alertctl send "$u" ALERT "$m" || true; fi
else
  echo "zyn-blind-watch: $u no longer sets ZYN_CUSTODY_UNSAFE_BLIND_MAINNET; switching off"
  systemctl disable --now "zyn-blind-watch@$u.timer" 2>/dev/null || true
fi
ZYNWATCH
chmod 755 /usr/local/sbin/zyn-blind-watch.t && mv -f /usr/local/sbin/zyn-blind-watch.t /usr/local/sbin/zyn-blind-watch
cat > /etc/systemd/system/zyn-blind-watch@.service <<'ZYNWATCH'
[Unit]
Description=Alert while %i runs with ZYN_CUSTODY_UNSAFE_BLIND_MAINNET
[Service]
Type=oneshot
EnvironmentFile=-/etc/zyn/alerts.env
ExecStart=/usr/local/sbin/zyn-blind-watch %i
ZYNWATCH
cat > /etc/systemd/system/zyn-blind-watch@.timer <<'ZYNWATCH'
[Unit]
Description=Hourly: alert while %i runs with ZYN_CUSTODY_UNSAFE_BLIND_MAINNET
[Timer]
OnBootSec=5min
OnUnitActiveSec=1h
Persistent=true
[Install]
WantedBy=timers.target
ZYNWATCH
systemctl daemon-reload
systemctl enable --now "zyn-blind-watch@$u.timer"
systemctl is-active --quiet "zyn-blind-watch@$u.timer" || { echo "FAIL the alert timer for $u did not start"; exit 1; }
echo "OK zyn-blind-watch@$u.timer"
REMOTE
IFS= read -r -d '' R_BLIND_WATCH_OFF <<'REMOTE' || true
# zyn-rollout:blind-watch-off
set -u
systemctl disable --now "zyn-blind-watch@$1.timer" 2>/dev/null || true
if systemctl is-active --quiet "zyn-blind-watch@$1.timer"; then echo "FAIL zyn-blind-watch@$1.timer still runs"; exit 1; fi
echo "OK zyn-blind-watch@$1.timer off"
REMOTE

# put-file <path> <sha256> <mode> <base64 of the bytes>: write a file the
# script made (never a secret), by a rename, and check its bytes.
IFS= read -r -d '' R_PUT_FILE <<'REMOTE' || true
# zyn-rollout:put-file
set -eu
f=$1 want=$2 mode=$3
[ -d "$(dirname "$f")" ] || { echo "FAIL no directory $(dirname "$f")"; exit 1; }
printf '%s' "$4" | base64 -d > "$f.t-zyn" 2>/dev/null || printf '%s' "$4" | base64 -D > "$f.t-zyn"
[ "$(sha256sum "$f.t-zyn" | cut -d" " -f1)" = "$want" ] || { rm -f "$f.t-zyn"; echo "FAIL $f: the bytes are not the ones sent"; exit 1; }
chmod "$mode" "$f.t-zyn" && mv -f "$f.t-zyn" "$f"
echo "OK $f $(sha256sum "$f" | cut -d" " -f1)"
REMOTE
IFS= read -r -d '' R_RM_FILE <<'REMOTE' || true
# zyn-rollout:rm-file
set -u
rm -f "$1"
[ ! -e "$1" ] && echo "OK $1 removed" || { echo "FAIL $1 is still there"; exit 1; }
REMOTE
