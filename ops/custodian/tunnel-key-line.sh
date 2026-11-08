#!/usr/bin/env bash
# The authorized_keys line a coordinator box (the sequencer or the standby)
# adds for one custodian's tunnel key: forward only, one listen port, no shell,
# no other forward (the same option set ops/harden-hosts.sh proves on each host).
#
#   ops/custodian/tunnel-key-line.sh <custodian's tunnel .pub file> <port> <comment>
#   ops/custodian/tunnel-key-line.sh --idle <pub file> <port> <comment>
#
# --idle writes the same key with its listen pinned to the dead port 9: the
# key authenticates and can forward nothing. That is how the standby holds a
# custodian's key until a promotion (ops/standby-tunnels.sh, RUNBOOK §5h-quater).
set -euo pipefail
idle=0
[ "${1:-}" = --idle ] && { idle=1; shift; }
[ $# = 3 ] || { sed -n '2,12p' "$0" >&2; exit 2; }
pub=$1 port=$2 comment=$3
[[ $port =~ ^[0-9]+$ ]] && [ "$port" -gt 1024 ] && [ "$port" -lt 65536 ] || { echo "port must be 1025-65535" >&2; exit 2; }
[[ $comment =~ ^[A-Za-z0-9._-]+$ ]] || { echo "the comment is letters, digits, . _ -" >&2; exit 2; }
read -r kt blob _ < "$pub"
case "$kt" in ssh-ed25519) ;; *) echo "$pub is not an ssh-ed25519 public key" >&2; exit 2 ;; esac
[[ $blob =~ ^AAAAC3NzaC1lZDI1NTE5AAAAI[A-Za-z0-9+/]{43}$ ]] || { echo "$pub does not hold an ed25519 key" >&2; exit 2; }
listen=$port
[ $idle = 1 ] && listen=9
printf 'restrict,port-forwarding,command="/bin/false",permitopen="127.0.0.1:9",permitlisten="127.0.0.1:%s" %s %s %s\n' "$listen" "$kt" "$blob" "$comment"
