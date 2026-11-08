#!/usr/bin/env bash
# Harden a custodian share host (docs/CUSTODIAN.md). The same ideas as
# ops/harden-hosts.sh, for one machine its own operator runs:
#
#   1. SSH: keys only, no root password, no forwarding served by this host
#   2. firewall: nothing inbound but SSH (or nothing at all, --no-inbound-ssh)
#   3. fail2ban on sshd
#   4. automatic security updates
#   5. the clock synchronised (custody frames carry a time and a replay floor)
#   6. checks, changing nothing: one share on this machine and no other,
#      owner-only modes, encrypted disk, swap
#
#   sudo ops/custodian/harden.sh [--no-inbound-ssh] [--admin-from <cidr>] [--yes]
#
# Every step shows what it changes and asks (y/N). Every file it rewrites is
# kept as <file>.bak-<date>. Debian/Ubuntu.
set -euo pipefail
stamp=$(date +%Y%m%d-%H%M%S)
no_ssh=0 admin_from="" YES=${YES:-0}
while [ $# -gt 0 ]; do
  case "$1" in
    --no-inbound-ssh) no_ssh=1; shift ;;
    --admin-from) admin_from=${2:?}; shift 2 ;;
    --yes) YES=1; shift ;;
    -h|--help) sed -n '2,18p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
ask() { if [ "$YES" = 1 ]; then echo "== $1"; return 0; fi; local a; read -r -p "$1 -- go? [y/N] " a; [ "$a" = y ] || { echo "   skipped"; return 1; }; }
warn() { echo "   !! $*"; }

echo "== 1/6 SSH"
sshd -T 2>/dev/null | grep -E '^(passwordauthentication|kbdinteractiveauthentication|permitrootlogin|allowtcpforwarding|x11forwarding) ' | sed 's/^/   now: /'
if [ ! -s /root/.ssh/authorized_keys ] && ! ls /home/*/.ssh/authorized_keys >/dev/null 2>&1; then
  warn "no authorized_keys for any account: key-only SSH would lock you out. Add your key first."
elif ask "sshd: keys only, PermitRootLogin prohibit-password, no TCP/X11/agent forwarding (drop-in 00-zyn-custodian.conf)"; then
  f=/etc/ssh/sshd_config.d/00-zyn-custodian.conf
  printf 'PasswordAuthentication no\nKbdInteractiveAuthentication no\nPermitRootLogin prohibit-password\nAllowTcpForwarding no\nAllowAgentForwarding no\nX11Forwarding no\nPermitTunnel no\n' > $f
  if ! sshd -t; then rm -f $f; echo "   sshd -t refused it; removed" >&2; exit 1; fi
  systemctl reload ssh 2>/dev/null || systemctl reload sshd 2>/dev/null || true
  echo "   done (a running session is kept; open a second one now to check your login)"
fi

echo "== 2/6 Firewall"
command -v ufw >/dev/null || { ask "install ufw" && DEBIAN_FRONTEND=noninteractive apt-get install -y -q ufw >/dev/null; }
if command -v ufw >/dev/null; then
  if [ $no_ssh = 1 ]; then
    msg="ufw: deny all incoming (console access only), allow outgoing"
  elif [ -n "$admin_from" ]; then
    msg="ufw: deny incoming except SSH from $admin_from, allow outgoing"
  else
    msg="ufw: deny incoming except SSH (rate-limited), allow outgoing"
  fi
  if ask "$msg"; then
    ufw default deny incoming >/dev/null; ufw default allow outgoing >/dev/null
    if [ $no_ssh = 0 ]; then
      if [ -n "$admin_from" ]; then ufw allow from "$admin_from" to any port 22 proto tcp >/dev/null; else ufw limit 22/tcp >/dev/null; fi
    fi
    ufw --force enable >/dev/null
    ufw status verbose | sed 's/^/   /'
  fi
fi
echo "   public listeners now:"
ss -tlnH | awk '{print $4}' | grep -vE '^(127\.|\[::1\])' | sed 's/^/     /' || true
ss -tlnH | awk '{print $4}' | grep -qE '(^|:)8210$' && ss -tlnH | awk '{print $4}' | grep -E ':8210$' | grep -vqE '^127\.0\.0\.1:' && warn "something listens on 8210 beyond loopback: the custodian must listen on 127.0.0.1 only"

echo "== 3/6 fail2ban"
if systemctl is-active --quiet fail2ban; then echo "   already running"
elif ask "install fail2ban with an sshd jail"; then
  DEBIAN_FRONTEND=noninteractive apt-get install -y -q fail2ban >/dev/null
  printf '[DEFAULT]\nbantime = 10m\nfindtime = 10m\nmaxretry = 6\n\n[sshd]\nenabled = true\n' > /etc/fail2ban/jail.d/zyn-custodian.local
  systemctl enable --now fail2ban >/dev/null 2>&1; systemctl restart fail2ban
  echo "   running"
fi

echo "== 4/6 Security updates"
if dpkg -s unattended-upgrades >/dev/null 2>&1; then echo "   unattended-upgrades installed"
elif ask "install unattended-upgrades (security updates only, no automatic reboot)"; then
  DEBIAN_FRONTEND=noninteractive apt-get install -y -q unattended-upgrades >/dev/null
  printf 'APT::Periodic::Update-Package-Lists "1";\nAPT::Periodic::Unattended-Upgrade "1";\n' > /etc/apt/apt.conf.d/20auto-upgrades
  echo "   on"
fi

echo "== 5/6 Clock"
if timedatectl show -p NTPSynchronized --value 2>/dev/null | grep -q yes; then echo "   synchronised"
elif ask "turn on time synchronisation (systemd-timesyncd)"; then
  timedatectl set-ntp true; sleep 3; timedatectl | sed 's/^/   /'
fi

echo "== 6/6 Checks (nothing is changed)"
shares=$(find /var /home /root /opt /srv /etc -xdev -name 'share-*.bin' 2>/dev/null || true)
n=$(printf '%s' "$shares" | grep -c . || true)
echo "   share files on this machine: $n"
printf '%s\n' "$shares" | grep . | sed 's/^/     /' || true
[ "$n" -le 1 ] || warn "more than one share on one machine: two shares here could reach the threshold together. Keep one."
for f in $shares; do p=$(stat -c %a "$f"); [ "$p" = 600 ] || warn "$f is mode $p (600 expected)"; done
for d in /var/lib/zyn-custody /var/lib/zyn-custody/share /etc/zyn-custody; do
  [ -d $d ] && { p=$(stat -c %a $d); case $p in 700|750) ;; *) warn "$d is mode $p" ;; esac; }
done
if lsblk -o TYPE 2>/dev/null | grep -q crypt; then echo "   an encrypted volume is present"; else warn "no encrypted volume found: the share sits on an unencrypted disk (see CUSTODIAN.md, requirements)"; fi
if [ -n "$(swapon --show=NAME --noheadings 2>/dev/null)" ] && ! swapon --show=NAME --noheadings | grep -q zram; then
  warn "swap is on a disk: a share in memory can be written to it. Turn swap off or encrypt it"
fi
echo "   backups of rewritten files end in .bak-$stamp (none are rewritten in place: drop-ins only)"
