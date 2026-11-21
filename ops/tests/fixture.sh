# shellcheck shell=bash
# The hosts as ops/tests/infra-rollout.test.sh starts them: the units the
# TOPOLOGY BLOCK names, on their old binaries, with their env files, shares and
# data. fake-ssh seeds a host the first time a scenario reaches it; from then
# on the real remote scripts change it (fakehost/lib.sh has the behaviour).
# Knobs read at seed time:
#   SOL_SHARE=1        the mainnet custodians also hold a Solana share
#   SOL_TESTNET=1      Hetzner's testnet custodian also holds a Solana share
#   INLINE_ENV=1       the testnet custodians set their env with Environment=
#                      lines in the unit and have no env file (as on 21 Nov 2026)
#   NO_ATTEST_MIRRORS=1  the replicas' env files lack ZYN_REPLICA_ATTEST_MIRRORS
#   NO_MIRROR_ATTEST_TOKEN=1  the mirror's env file lacks ZYN_MIRROR_ATTEST_TOKEN
#   HOSTILE_DATA, HOSTILE_ADDR  values a hostile host prints

# fx_addr_owner <chain> <address>: which custodian the coordinator of that
# chain reaches at that address (its tunnels): "<host> <unit>", air, or nothing.
fx_addr_owner() {
  case $1:$2 in
    212:127.0.0.1:8210) echo "hetzner zyn-custodian" ;;
    212:127.0.0.1:8311) echo "contabo zyn-custodian-testnet" ;;
    212:127.0.0.1:8411) echo "wsl zyn-custodian" ;;
    26460:127.0.0.1:8212) echo "hetzner zyn-custodian-main" ;;
    26460:127.0.0.1:8211) echo "wsl zyn-custodian-main" ;;
    26460:127.0.0.1:8213) echo air ;;
  esac
}
fx_host_of_target() {
  case $1 in
    wsl:*) echo wsl ;;
    *168.119.53.39) echo hetzner ;;
    *95.111.240.24) echo contabo ;;
    *192.168.1.21) echo windows ;;
  esac
}

# unit <name> k=v...: a unit definition on the host being seeded ($H)
unit() { local u=$1; shift; mkdir -p "$H/.units"; printf '%s\n' "$@" > "$H/.units/$u"; }
envfile() { local f=$H/etc/zyn/$1.env; shift; mkdir -p "$(dirname "$f")"; printf '%s\n' "$@" > "$f"; chmod 600 "$f"; }
oldbin() { mkdir -p "$H/usr/local/bin"; [ -f "$H/usr/local/bin/$1" ] || { printf '#!/bin/sh\n# old-zyn %s\nexit 0\n' "$1" > "$H/usr/local/bin/$1"; chmod 755 "$H/usr/local/bin/$1"; }; }
share() { # <dir> <id hex byte>: one share, public.bin, viewing.hex
  mkdir -p "$1"
  printf 'id=%s\n' "$(printf "$2%.0s" $(seq 32))" > "$1/share-1.bin"
  echo public > "$1/public.bin"
  printf "%0192d\n" 0 | tr 0 a > "$1/viewing.hex"
  chmod 644 "$1/share-1.bin" "$1/public.bin" "$1/viewing.hex"
}
custodian() { # <unit> <chain> <listen port> <id byte>
  local u=$1 d=$H/var/zyn/$1
  share "$d" "$4"
  oldbin zyn-custodian
  unit "$u" kind=custodian "exec=$H/usr/local/bin/zyn-custodian" "envfile=$H/etc/zyn/$u.env" user=root "chain=$2"
  if { [ -n "${SOL_SHARE:-}" ] && [ "$2" = 26460 ]; } || { [ -n "${SOL_TESTNET:-}" ] && [ "$2" = 212 ] && [ "$H" = "$(hroot hetzner)" ]; }; then
    share "$H/var/zyn/$u-sol" 99
    envfile "$u" "ZYN_CUSTODY_SHARE=$d" "ZYN_CUSTODY_LISTEN=127.0.0.1:$3" "ZYN_CUSTODY_SOLANA_SHARE=$H/var/zyn/$u-sol"
  elif [ -n "${INLINE_ENV:-}" ] && [ "$2" = 212 ]; then
    unit "$u" kind=custodian "exec=$H/usr/local/bin/zyn-custodian" user=root "chain=$2" "environment=ZYN_CUSTODY_SHARE=$d ZYN_CUSTODY_LISTEN=127.0.0.1:$3"
  else
    envfile "$u" "ZYN_CUSTODY_SHARE=$d" "ZYN_CUSTODY_LISTEN=127.0.0.1:$3"
  fi
}
node() { # <unit> <chain> <rpc> <custodians>
  local u=$1 d=$H/var/lib/zyn/$1
  mkdir -p "$d/journal" "$H/var/lib/zyn/vault-public-$2"
  echo 3599990 > "$d/chain-$2.bridge"; echo held > "$d/chain-$2.deposit-accounts"
  echo public > "$H/var/lib/zyn/vault-public-$2/public.bin"
  oldbin zyn-object-node
  unit "$u" kind=node "exec=$H/usr/local/bin/zyn-object-node" "envfile=$H/etc/zyn/$u.env" user=zyn "chain=$2" "rpc=$3"
  envfile "$u" "ZYN_DATA_DIR=${HOSTILE_DATA:-$d}" ZYN_EPOCH_SECS=10 "ZYN_CHAIN_ID=$2" "ZYN_CUSTODIANS=${HOSTILE_ADDR:-$4}" \
    "ZYN_VAULT_PUBLIC=$H/var/lib/zyn/vault-public-$2" "ZYN_DA_MIRRORS=http://127.0.0.1:8181|<token>"
  mkdir -p "$H/.state"; printf 'epoch=5000\nanchored=4990\n' > "$H/.state/$u"
}
replica() { # <unit> <chain>
  local u=$1
  oldbin zyn-object-replica
  unit "$u" kind=replica "exec=$H/usr/local/bin/zyn-object-replica" "envfile=$H/etc/zyn/$u.env" user=root "chain=$2"
  if [ -n "${NO_ATTEST_MIRRORS:-}" ]; then envfile "$u" "ZYN_REPLICA_DIR=$H/var/lib/zyn/replica-$2"
  else envfile "$u" "ZYN_REPLICA_DIR=$H/var/lib/zyn/replica-$2" "ZYN_REPLICA_ATTEST_MIRRORS=http://127.0.0.1:8181|<token>"; fi
  mkdir -p "$H/var/lib/zyn/replica-$2"
}
zynscan() { # <unit> <chain> <data>
  oldbin zynscan
  # Its unit sets a wrong chain in Environment=; the env file, which systemd
  # reads after it, puts it right (phase 3's preflight must keep that order).
  unit "$1" kind=zynscan "exec=$H/usr/local/bin/zynscan" "envfile=$H/etc/zyn/$1.env" user=root port=8093 "chain=$2" "environment=ZYN_CHAIN_ID=999 ZYN_SCAN_REFRESH=5"
  envfile "$1" "ZYN_SCAN_DATA=$3" "ZYN_CHAIN_ID=$2" "ZYN_SCAN_LISTEN=127.0.0.1:8093"
}

fx_seed_host() { # <name>: the host as it is before the rollout
  H=$(hroot "$1")
  mkdir -p "$H/root" "$H/etc/zyn" "$H/etc/systemd/system" "$H/var/log/journal" "$H/run" "$H/.state" "$H/.transient"
  : > "$H/.journal"
  case $1 in
    hetzner)
      node zyn-object-node 212 8499 127.0.0.1:8210,127.0.0.1:8311,127.0.0.1:8411
      unit zebra kind=zebra port=18232
      zynscan zynscan 212 "$H/var/lib/zyn/zyn-object-node"
      oldbin zyn-mirror
      unit zyn-mirror kind=mirror "exec=$H/usr/local/bin/zyn-mirror" "envfile=$H/etc/zyn/zyn-mirror.env" user=root
      if [ -n "${NO_MIRROR_ATTEST_TOKEN:-}" ]; then envfile zyn-mirror "ZYN_MIRROR_DIR=$H/var/lib/zyn/mirror"
      else envfile zyn-mirror "ZYN_MIRROR_DIR=$H/var/lib/zyn/mirror" "ZYN_MIRROR_ATTEST_TOKEN=<attest-token>"; fi
      custodian zyn-custodian 212 8210 a1
      custodian zyn-custodian-main 26460 8212 d4
      # The backup env phase 3b needs, filled in as the user would.
      printf 'secret\n' > "$H/etc/zyn/backup-sign.key"; chmod 600 "$H/etc/zyn/backup-sign.key"
      envfile backup-212 ZYN_BACKUP_CHAIN=212 "ZYN_BACKUP_DATA_DIR=$H/var/lib/zyn/zyn-object-node" "ZYN_BACKUP_TO=zynseal1:offline" "ZYN_BACKUP_DEST=dir:/backups" "ZYN_BACKUP_WORK=$H/var/lib/zyn/backup" "ZYN_BACKUP_SIGN_KEY=$H/etc/zyn/backup-sign.key" ;;
    contabo)
      node zyn-object-mainnet 26460 8599 127.0.0.1:8212,127.0.0.1:8211,127.0.0.1:8213
      unit zebra kind=zebra port=8232
      zynscan zynscan-mainnet 26460 "$H/var/lib/zyn/zyn-object-mainnet"
      replica zyn-object-replica 212
      custodian zyn-custodian-testnet 212 8311 b2 ;;
    wsl)
      custodian zyn-custodian 212 8411 c3
      custodian zyn-custodian-main 26460 8211 e5
      replica zyn-object-replica-main 26460 ;;
    windows) mkdir -p "$H/mnt/c/Users/tobia" ;;
  esac
  local u k
  for u in $(units_of "$1"); do
    k=$(udef "$1" "$u" kind)
    echo "$1 $u $k" >> "$FAKE_DIR/world/index"
    case $k in zebra) ;; *) fh_start "$1" "$u" ;; esac
  done
}
