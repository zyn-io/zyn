#!/usr/bin/env bash
# Install a custodian share host for an outside custodian (docs/CUSTODIAN.md).
# Run as root on the custodian's own Linux host (systemd), from a checkout.
#
#   ops/custodian/install.sh [--bin-dir <dir>] [--tunnel <name>]…
#                             binaries, user, directories, units, and one tunnel
#                             key per coordinator box (default: primary, standby).
#                             Starts nothing. Prints the public keys to send.
#   ops/custodian/install.sh --pin <name> <known_hosts file>
#                             pin the coordinator box's host key for tunnel <name>
#   ops/custodian/install.sh --start
#                             after the ceremony: check, then start the custodian
#                             and the primary tunnel (the standby tunnel stays off)
#   ops/custodian/install.sh --status
#   ops/custodian/install.sh --check-env <file>
#                             the checks --start makes on custodian.env, alone
#                             (no root needed): no placeholder, no unsafe
#                             override, and on 26460 a spend policy and its key
#
# The host takes no inbound connection for custody: it opens the tunnels.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
etc=/etc/zyn-custody state=/var/lib/zyn-custody user=zyn-custody
mode=install bin_dir="" tunnels=()
die() { echo "install.sh: $*" >&2; exit 1; }
say() { echo "== $*"; }
while [ $# -gt 0 ]; do
  case "$1" in
    --bin-dir) bin_dir=${2:?}; shift 2 ;;
    --tunnel) tunnels+=("${2:?}"); shift 2 ;;
    --pin) mode=pin; pin_name=${2:?}; pin_file=${3:?}; shift 3 ;;
    --start) mode=start; shift ;;
    --status) mode=status; shift ;;
    --check-env) mode=check-env; check_file=${2:?}; shift 2 ;;
    -h|--help) sed -n '2,22p' "$0"; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done
# check_env <custodian.env>: refuse what would start a share unsafely. The
# custodian's own error, when it does not start without a policy, names the
# override that signs anything: this refuses that override wherever it is.
check_env() {
  local f=$1 chain
  [ -f "$f" ] || die "no $f"
  if grep -nE '^[^#]*<[A-Z_]+>' "$f"; then die "$f still has placeholders"; fi
  if grep -nE '^[[:space:]]*(export[[:space:]]+)?ZYN_CUSTODY_UNSAFE_BLIND_[A-Z_]*=' "$f"; then
    die "$f sets a ZYN_CUSTODY_UNSAFE_BLIND_* override: the custodian would sign anything the coordinator sends. Remove it; ask the team for the policy lines instead (custodian.env.example)"
  fi
  chain=$(sed -n 's/^ZYN_CUSTODY_CHAIN=//p' "$f" | tail -1)
  [ -n "$chain" ] || die "$f has no ZYN_CUSTODY_CHAIN"
  if [ "$chain" = 26460 ]; then
    grep -qE '^ZYN_CUSTODY_POLICY=(observe|enforce)$' "$f" || die "$f: a mainnet share needs ZYN_CUSTODY_POLICY=observe or enforce"
    grep -qE '^ZYN_CUSTODY_VAULT_FVK=/' "$f" || die "$f: a mainnet share needs ZYN_CUSTODY_VAULT_FVK (the viewing.hex beside the share)"
    grep -qE '^ZYN_CUSTODY_REPLICA_KEYS=[0-9a-f]{64}' "$f" || die "$f: a mainnet share needs ZYN_CUSTODY_REPLICA_KEYS (the team gives them)"
  fi
  echo "  $f: ok"
}
[ ${#tunnels[@]} -gt 0 ] || tunnels=(primary standby)
if [ "$mode" = check-env ]; then check_env "$check_file"; exit 0; fi
[ "$(id -u)" = 0 ] || die "run as root"
command -v systemctl >/dev/null || die "this needs systemd"

share_count() { find "$state/share" -maxdepth 1 -name 'share-*.bin' 2>/dev/null | wc -l | tr -d ' '; }

case "$mode" in
status)
  for b in zyn-custodian zyn-dkg; do [ -x /usr/local/bin/$b ] && echo "  $b installed" || echo "  $b MISSING"; done
  echo "  shares in $state/share: $(share_count) (must be exactly 1)"
  for t in "$etc"/tunnel-*.env; do [ -e "$t" ] && echo "  tunnel $(basename "$t" .env | sed 's/^tunnel-//'): $(systemctl is-active "zyn-custody-tunnel@$(basename "$t" .env | sed 's/^tunnel-//')" 2>/dev/null)"; done
  systemctl is-active zyn-custodian >/dev/null 2>&1 && echo "  zyn-custodian active" || echo "  zyn-custodian not running"
  exit 0 ;;
pin)
  [[ $pin_name =~ ^[a-z0-9-]+$ ]] || die "tunnel names are a-z 0-9 -"
  n=$(grep -cvE '^\s*(#|$)' "$pin_file" || true)
  [ "$n" -ge 1 ] || die "$pin_file holds no host key line"
  grep -vE '^\s*(#|$)' "$pin_file" | while read -r h kt blob; do
    case "$kt" in ssh-ed25519|ecdsa-sha2-nistp256|ssh-rsa) ;; *) die "$pin_file: '$kt' is not a host key type" ;; esac
  done
  install -o root -g $user -m 640 "$pin_file" "$etc/known_hosts_$pin_name"
  echo "  pinned: $etc/known_hosts_$pin_name"
  ssh-keygen -lf "$etc/known_hosts_$pin_name" | sed 's/^/  /'
  exit 0 ;;
start)
  [ -f $etc/custodian.env ] || die "run install.sh first"
  check_env $etc/custodian.env
  [ "$(share_count)" = 1 ] || die "$state/share must hold exactly one share-*.bin (it holds $(share_count))"
  [ -f $state/share/public.bin ] || die "$state/share/public.bin is missing"
  for f in $state/share/share-*.bin; do p=$(stat -c %a "$f"); [ "$p" = 600 ] || die "$f is mode $p; shares are 600"; done
  [ -f $etc/tunnel-primary.env ] || die "$etc/tunnel-primary.env is missing"
  grep -nE '^[^#]*<[A-Z_]+>' $etc/tunnel-primary.env && die "$etc/tunnel-primary.env still has placeholders"
  [ -s $etc/known_hosts_primary ] || die "the primary coordinator's host key is not pinned: install.sh --pin primary <file>"
  systemctl enable --now zyn-custodian.service
  sleep 2
  systemctl is-active --quiet zyn-custodian || { journalctl -u zyn-custodian -n 20 --no-pager; die "the custodian did not start"; }
  systemctl enable --now zyn-custody-tunnel@primary.service
  sleep 5
  systemctl is-active --quiet zyn-custody-tunnel@primary || { journalctl -u zyn-custody-tunnel@primary -n 20 --no-pager; die "the tunnel did not come up"; }
  say "custodian and primary tunnel running"
  if [ -f $etc/tunnel-standby.env ]; then
    systemctl disable --now zyn-custody-tunnel@standby.service 2>/dev/null || true
    echo "  the standby tunnel is installed and OFF: the team asks you to start it only on a promotion"
  fi
  journalctl -u zyn-custodian -n 3 --no-pager | sed 's/^/  /'
  if grep -q '^ZYN_CUSTODY_LEDGER_INIT=yes' $etc/custodian.env; then
    echo "  the outflow ledger exists now: remove ZYN_CUSTODY_LEDGER_INIT=yes from $etc/custodian.env (a later start with it would forget what was signed)"
  fi
  exit 0 ;;
esac

say "binaries"
if [ -n "$bin_dir" ]; then
  for b in zyn-custodian zyn-dkg; do [ -x "$bin_dir/$b" ] || die "$bin_dir/$b is missing"; done
else
  command -v cargo >/dev/null || die "no cargo: install Rust (rustup.rs), or pass --bin-dir with prebuilt binaries"
  (cd "$repo" && CARGO_PROFILE_RELEASE_DEBUG=0 cargo build --release --locked -p zynzapd --bin zyn-custodian --bin zyn-dkg)
  bin_dir="$repo/target/release"
fi
install -m 755 "$bin_dir/zyn-custodian" "$bin_dir/zyn-dkg" /usr/local/bin/
sha256sum /usr/local/bin/zyn-custodian /usr/local/bin/zyn-dkg | sed 's/^/  /'

say "user and directories"
id $user >/dev/null 2>&1 || useradd --system --home-dir $state --shell /usr/sbin/nologin $user
install -d -o root -g $user -m 750 $etc
install -d -o $user -g $user -m 700 $state $state/share $state/tunnel
[ -f $etc/custodian.env ] || install -o root -g $user -m 640 "$here/custodian.env.example" $etc/custodian.env

say "units"
install -m 644 "$here/zyn-custodian.service" "$here/zyn-custody-tunnel@.service" /etc/systemd/system/
systemctl daemon-reload

say "tunnel keys (one per coordinator box)"
for t in "${tunnels[@]}"; do
  [[ $t =~ ^[a-z0-9-]+$ ]] || die "tunnel names are a-z 0-9 -"
  k=$state/tunnel/id_ed25519_$t
  [ -f "$k" ] || runuser -u $user -- ssh-keygen -q -t ed25519 -N '' -C "zyn-custody-$(hostname -s)-$t" -f "$k"
  if [ ! -f $etc/tunnel-$t.env ]; then
    sed -e "s#<name>#$t#g" "$here/tunnel.env.example" > $etc/tunnel-$t.env
    chown root:$user $etc/tunnel-$t.env; chmod 640 $etc/tunnel-$t.env
  fi
  echo "  $t: $(cat "$k.pub")"
done
cat <<EOM

Next (docs/CUSTODIAN.md):
  1. Harden the host: $here/harden.sh
  2. Send the team the public key line(s) above, one per coordinator box. Get back,
     for each: the host, the tunnel account, your assigned port and the box's host
     key. Pin each: $0 --pin <name> <host key file>; fill in $etc/tunnel-<name>.env.
  3. Join the ceremony (CUSTODIAN.md, "The ceremony"): zyn-dkg join … $state/share
  4. Fill in $etc/custodian.env, then: $0 --start
EOM
