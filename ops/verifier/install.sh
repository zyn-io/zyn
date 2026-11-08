#!/usr/bin/env bash
# Install an outside verifier of Zyn (docs/VERIFIER.md). Run as root on the
# verifier's own Linux host (systemd), from a checkout of the repository.
#
#   ops/verifier/install.sh                 install binaries, user, dirs, units; make the
#                                           verifier key and print its card. Starts nothing.
#   ops/verifier/install.sh --start         after the key handover: check the config and
#                                           start the replica and the attest timer
#   ops/verifier/install.sh --container     build the container image instead (compose.yml)
#   ops/verifier/install.sh --status        what is installed and running
#
# Options:
#   --bin-dir <dir>   use prebuilt zyn-object-replica and zyn-verifier from <dir>
#                     (default: build them with cargo from this checkout)
#   --name <name>     the name on your verifier card (default: the host name)
#
# It opens no port and needs no inbound connection: the replica reads the
# public DA mirror and your own Zcash node, and the attestations it writes are
# files you serve with whatever you already use for static files.
set -euo pipefail

mode=install bin_dir="" name=$(hostname -s 2>/dev/null || echo verifier)
while [ $# -gt 0 ]; do
  case "$1" in
    --start) mode=start; shift ;;
    --container) mode=container; shift ;;
    --status) mode=status; shift ;;
    --bin-dir) bin_dir=${2:?}; shift 2 ;;
    --name) name=${2:?}; shift 2 ;;
    -h|--help) sed -n '2,22p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
etc=/etc/zyn-verifier
state=/var/lib/zyn-verifier
user=zyn-verifier

die() { echo "install.sh: $*" >&2; exit 1; }
say() { echo "== $*"; }

if [ "$mode" = container ]; then
  command -v docker >/dev/null || die "docker is not installed"
  say "building the image zyn-verifier from $repo"
  docker build -f "$here/Dockerfile" -t zyn-verifier "$repo"
  [ -f "$here/verifier.env" ] || { cp "$here/verifier.env.example" "$here/verifier.env"; chmod 600 "$here/verifier.env"; }
  cat <<EOM
Next:
  1. Make your verifier key and card (inside the state volume):
       docker compose -f $here/compose.yml run --rm --entrypoint zyn-verifier replica keygen /var/lib/zyn-verifier/verifier.key $name
  2. Send the card to the team; read them its fingerprint on a call.
  3. Put the handover file in the volume and open it:
       docker compose -f $here/compose.yml run --rm --entrypoint zyn-verifier replica open-keys \\
         --key /var/lib/zyn-verifier/verifier.key --from <team key> --in /var/lib/zyn-verifier/handover.bin \\
         --out-dir /var/lib/zyn-verifier/keys
  4. Fill in $here/verifier.env (no <…> left), then: docker compose -f $here/compose.yml up -d
EOM
  exit 0
fi

[ "$(id -u)" = 0 ] || die "run as root (it creates a system user and installs units)"
command -v systemctl >/dev/null || die "this host has no systemd; use --container"

if [ "$mode" = status ]; then
  for b in zyn-object-replica zyn-verifier; do [ -x /usr/local/bin/$b ] && echo "  $b installed" || echo "  $b MISSING"; done
  [ -f $state/verifier.key ] && echo "  verifier key present" || echo "  no verifier key"
  for k in da.key vault.fvk; do [ -f $state/keys/$k ] && echo "  $k present" || echo "  $k not handed over yet"; done
  systemctl --no-pager --lines=0 status zyn-verifier-replica.service zyn-verifier-attest.timer 2>/dev/null | grep -E '●|Active:' || true
  ls -1 $state/public 2>/dev/null | sed 's/^/  published: /' || true
  exit 0
fi

if [ "$mode" = start ]; then
  [ -f $etc/verifier.env ] || die "$etc/verifier.env is missing: run install.sh first"
  if grep -nE '^[^#]*<[A-Z_a-z :]+>' $etc/verifier.env; then
    die "$etc/verifier.env still has placeholders (above)"
  fi
  for k in da.key; do [ -s $state/keys/$k ] || die "$state/keys/$k is missing: open the handover first (docs/VERIFIER.md, step 3)"; done
  [ -s $state/keys/vault.fvk ] || echo "  note: no vault.fvk — the replica replays but does not check anchors on Zcash, and its attestations say so"
  perm=$(stat -c %a $etc/verifier.env); [ "$perm" = 600 ] || die "$etc/verifier.env is mode $perm; make it 600"
  say "one pass first, in the foreground"
  if ! ( set -a; . $etc/verifier.env; set +a; ZYN_REPLICA_ONCE=1 runuser -u $user -- /usr/local/bin/zyn-object-replica ); then
    die "the first pass failed (above); nothing was started"
  fi
  systemctl enable --now zyn-verifier-replica.service zyn-verifier-attest.timer
  say "started. Publish $state/public/ (static files) and tell the team its URL."
  exit 0
fi

say "binaries"
if [ -n "$bin_dir" ]; then
  for b in zyn-object-replica zyn-verifier; do [ -x "$bin_dir/$b" ] || die "$bin_dir/$b is missing"; done
else
  command -v cargo >/dev/null || die "no cargo: install Rust (rustup.rs), or pass --bin-dir with prebuilt binaries"
  (cd "$repo" && CARGO_PROFILE_RELEASE_DEBUG=0 cargo build --release --locked -p zynzapd --bin zyn-object-replica --bin zyn-verifier)
  bin_dir="$repo/target/release"
fi
install -m 755 "$bin_dir/zyn-object-replica" "$bin_dir/zyn-verifier" /usr/local/bin/
echo "  /usr/local/bin/zyn-object-replica, /usr/local/bin/zyn-verifier"

say "user and directories"
id $user >/dev/null 2>&1 || useradd --system --home-dir $state --shell /usr/sbin/nologin $user
install -d -o root -g root -m 755 $etc
install -d -o $user -g $user -m 700 $state $state/replica $state/keys
install -d -o $user -g $user -m 755 $state/public
if [ ! -f $etc/verifier.env ]; then
  install -o root -g root -m 600 "$here/verifier.env.example" $etc/verifier.env
  echo "  $etc/verifier.env written from the example: fill in the <…> values"
else
  echo "  $etc/verifier.env kept as it is"
fi

say "units"
install -m 644 "$here/zyn-verifier-replica.service" "$here/zyn-verifier-attest.service" "$here/zyn-verifier-attest.timer" /etc/systemd/system/
systemctl daemon-reload
echo "  installed, not started (install.sh --start, after the handover)"

say "your verifier key"
if [ -f $state/verifier.key ]; then
  echo "  $state/verifier.key exists; your card:"
  runuser -u $user -- /usr/local/bin/zyn-verifier card $state/verifier.key "$name"
else
  runuser -u $user -- /usr/local/bin/zyn-verifier keygen $state/verifier.key "$name"
fi
cat <<EOM

Next (docs/VERIFIER.md):
  1. Send the card line above to the team. Read them its fingerprint on a call.
  2. They send you a handover file. Open it as $user:
       sudo -u $user zyn-verifier open-keys --key $state/verifier.key --from <team key> \\
         --in <handover file> --out-dir $state/keys
     and compare the fingerprints it prints with theirs.
  3. Fill in $etc/verifier.env, then: $0 --start
EOM
