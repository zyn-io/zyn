#!/usr/bin/env bash
# Alerting: a relay on each host, a dead-man watcher on each host watching the
# other, and every Zyn unit pointed at its own host's relay.
#
#   ops/alerts-setup.sh install <hetzner|contabo> <bin-dir>   # copy, write env files, install units (starts nothing yet)
#   ops/alerts-setup.sh start   <hetzner|contabo>             # after the bot token and chat id are in place
#   ops/alerts-setup.sh test    <hetzner|contabo>             # sends one test alert through the local relay
#   ops/alerts-setup.sh status  <hetzner|contabo>
#
# <bin-dir> holds release builds of zyn-alertd, zyn-watchdog and zyn-alertctl
# (linux; Hetzner is aarch64, Contabo x86_64: build each for its host).
#
# SECRETS. Nothing secret is in the repo or in this script.
#   * The Telegram bot token and the owner's chat id are NOT written by this
#     script. It writes /etc/zyn/alertd.env and /etc/zyn/watchdog.env with
#     <PUT ... HERE> placeholders; you edit them on the host (mode 600), then run
#     `start`. `start` refuses while a placeholder is left.
#   * Who sees what. /etc/zyn/alerts.env holds only what a SENDER needs (relay URL,
#     the post secret, the source name) and is loaded by the zyn-* drop-ins and the
#     alert-tail/alert-failed units. The token and chat id are in /etc/zyn/alertd.env,
#     loaded by zyn-alertd.service alone, and in watchdog.env for the watcher's
#     Telegram fallback (zyn-watchdog.service alone). No daemon that faces the
#     internet, and no bridge, has the token in its environment. `install` ends with
#     a check of exactly that, and `selftest` runs the same check on this script.
#   * The shared relay secret (poster -> relay) is generated on the host with
#     openssl and never printed.
#   * The watcher heartbeat key must be the same on both hosts: it is generated
#     once on THIS machine in ${ZYN_ALERTS_SECRETS:-$HOME/.zyn-alerts}/watch.key
#     (mode 600, outside the repo) and sent over ssh to both hosts.
#
# WHAT RUNS WHERE (each host symmetrical):
#   zyn-alertd        relay, 127.0.0.1:8498, Telegram out
#   zyn-watchdog      checks the OTHER host through an ssh tunnel (below), posts to the
#                     local relay, falls back to Telegram directly if the relay is down
#   zyn-watch-tunnel  ssh -L to the other host's loopback health doors (needs the key at
#                     /etc/zyn/watch-tunnel.key, a restricted key you authorise on the peer;
#                     RUNBOOK "Alerts" says how)
#   zyn-alert-tail@zyn-custodian   the custodian's log lines (refusals, spend policy) -> relay
#   zyn-alert-failed@  OnFailure= for every zyn-* unit: a unit that systemd gave up on says so
#   drop-in alerts.conf on every zyn-* unit: ZYN_ALERT_URL/SECRET/SOURCE + a health door port
set -euo pipefail

cmd=${1:?install | start | test | status | verify | selftest}

# The rule, as a check on a text: only zyn-alertd.service may load alertd.env, and
# nothing but zyn-watchdog.service may load watchdog.env. $1 = a file to read.
selftest_file() {
  awk '
    /Description=Zyn alert relay/ { unit = "alertd" }
    /Description=Zyn dead-man watcher/ { unit = "watchdog" }
    /Description=(Loopback tunnel|Zyn alerts from|Say that)/ { unit = "other" }
    /^ *EnvironmentFile=.*alertd\.env/ { if (unit != "alertd") { print "alertd.env loaded outside zyn-alertd.service: " $0; bad = 1 } n++ }
    /^ *EnvironmentFile=.*watchdog\.env/ { if (unit != "watchdog") { print "watchdog.env loaded outside zyn-watchdog.service: " $0; bad = 1 } }
    /echo "EnvironmentFile=.*(alertd|watchdog)\.env/ { print "a drop-in loads a daemon-only file: " $0; bad = 1 }
    END { if (n != 1) { print "expected exactly one EnvironmentFile for alertd.env, found " n+0; bad = 1 } exit bad }
  ' "$1"
}
if [ "$cmd" = selftest ]; then
  selftest_file "$0" && echo "selftest ok: only zyn-alertd.service loads alertd.env; no drop-in loads a daemon-only file"
  exit $?
fi
host=${2:-}
[ -n "$host" ] || { echo "which host: hetzner or contabo" >&2; exit 2; }
case $host in
  contabo) to=root@95.111.240.24; peer=hetzner; peer_to=root@168.119.53.39 ;;
  hetzner) to=root@168.119.53.39; peer=contabo; peer_to=root@95.111.240.24 ;;
  *) echo "unknown host $host" >&2; exit 2 ;;
esac

# Loopback ports of the health doors, same on both hosts. The peer's are reached at port+10000.
# Check these against the unit files before the first install.
NODE_PORT=8399        # zyn-object-node JSON-RPC (ZYN_LISTEN)
SCAN_PORT=8090        # zynscan (ZYN_SCAN_LISTEN)
RELAY_PORT=8498
WATCH_PORT=8496
# unit:port (plain list: this runs under the Mac's bash 3.2, which has no associative arrays)
DOORS="zyn-sol-bridge:9101 zyn-eth-bridge:9102 zyn-btc-bridge:9103 zyn-lightd:9104 zyn-object-replica:9105"
OFF=10000

ssh_to() { ssh -o BatchMode=yes "$to" "$@"; }

case $cmd in
install)
  bindir=${3:?directory with zyn-alertd, zyn-watchdog, zyn-alertctl}
  for b in zyn-alertd zyn-watchdog zyn-alertctl; do [ -x "$bindir/$b" ] || { echo "missing $bindir/$b" >&2; exit 2; }; done
  secrets=${ZYN_ALERTS_SECRETS:-$HOME/.zyn-alerts}
  mkdir -p "$secrets"; chmod 700 "$secrets"
  [ -f "$secrets/watch.key" ] || { umask 077; openssl rand -hex 24 > "$secrets/watch.key"; }
  chmod 600 "$secrets/watch.key"

  scp -q "$bindir/zyn-alertd" "$bindir/zyn-watchdog" "$bindir/zyn-alertctl" "$to:/tmp/"
  # The heartbeat key goes in over stdin: not on a command line, not echoed.
  ssh_to "umask 077; mkdir -p /etc/zyn; cat > /etc/zyn/.watch.key.new" < "$secrets/watch.key"

  # Targets: the peer's loopback doors, as forwarded by the tunnel unit.
  targets="node|$peer node|http://127.0.0.1:$((NODE_PORT+OFF))/"
  targets="$targets;scan|$peer zynscan|http://127.0.0.1:$((SCAN_PORT+OFF))"
  ports=""
  for d in $DOORS; do u=${d%%:*}; p=${d##*:}; ports="$ports $p"
    targets="$targets;health|$peer ${u#zyn-}|http://127.0.0.1:$((p+OFF))/health|600"; done
  targets="$targets;relay|$peer relay|http://127.0.0.1:$((RELAY_PORT+OFF))/health"
  targets="$targets;peer|$peer watcher|http://127.0.0.1:$((WATCH_PORT+OFF))/heartbeat"
  fwd=""
  for p in $NODE_PORT $SCAN_PORT $RELAY_PORT $WATCH_PORT $ports; do fwd="$fwd -L 127.0.0.1:$((p+OFF)):127.0.0.1:$p"; done

  # ssh joins its arguments into one string for the remote shell: quote them first.
  q=$(printf '%q ' "$host" "$targets" "$fwd" "$peer_to" "$DOORS")
  ssh_to "bash -s -- $q" <<'REMOTE'
set -euo pipefail
host=$1 targets=$2 fwd=$3 peer_to=$4
doors=$5
door_of() { for d in $doors; do [ "${d%%:*}" = "$1" ] && echo "${d##*:}"; done; true; }
install -m 755 /tmp/zyn-alertd /tmp/zyn-watchdog /tmp/zyn-alertctl /usr/local/bin/
rm -f /tmp/zyn-alertd /tmp/zyn-watchdog /tmp/zyn-alertctl
mkdir -p /etc/zyn
umask 077

# The watch key is replaced only when it changed, never regenerated here.
mv /etc/zyn/.watch.key.new /etc/zyn/watch.key

if [ ! -f /etc/zyn/alerts.env ]; then
  secret=$(openssl rand -hex 24)
  # What a sender needs, and nothing else. Loaded by every zyn-* unit.
  cat > /etc/zyn/alerts.env <<EOF
ZYN_ALERT_URL=http://127.0.0.1:8498/alert
ZYN_ALERT_SECRET=$secret
ZYN_ALERT_SOURCE=$host
EOF
  echo "wrote /etc/zyn/alerts.env (sender settings only)"
else
  echo "/etc/zyn/alerts.env exists; left as it is"
fi
if [ ! -f /etc/zyn/alertd.env ]; then
  secret=$(sed -n 's/^ZYN_ALERT_SECRET=//p' /etc/zyn/alerts.env)
  cat > /etc/zyn/alertd.env <<EOF
# Loaded by zyn-alertd.service alone. Mode 600. Put the bot token and the owner's
# chat id here, on this host, and nowhere else in the repo or on a command line.
ZYN_ALERTD_SECRET=$secret
ZYN_ALERTD_LISTEN=127.0.0.1:8498
ZYN_ALERTD_TOKEN=<PUT BOT TOKEN HERE>
ZYN_ALERTD_CHAT=<PUT OWNER CHAT ID HERE>
EOF
  echo "wrote /etc/zyn/alertd.env (placeholders for the token and chat id)"
else
  echo "/etc/zyn/alertd.env exists; left as it is"
fi

if [ ! -f /etc/zyn/watchdog.env ]; then
  secret=$(sed -n 's/^ZYN_ALERT_SECRET=//p' /etc/zyn/alerts.env)
  cat > /etc/zyn/watchdog.env <<EOF
ZYN_WATCH_NAME=$host
ZYN_WATCH_TARGETS=$targets
ZYN_WATCH_INTERVAL=30
ZYN_WATCH_RELAY=http://127.0.0.1:8498/alert
ZYN_WATCH_RELAY_KEY=$secret
ZYN_WATCH_LISTEN=127.0.0.1:8496
ZYN_WATCH_KEY=$(cat /etc/zyn/watch.key)
# Fallback when the relay is down: the same bot, straight to Telegram.
ZYN_WATCH_TG_TOKEN=<PUT BOT TOKEN HERE>
ZYN_WATCH_TG_CHAT=<PUT OWNER CHAT ID HERE>
# Optional third watcher for the case where both hosts die: a dead-man ping URL
# (healthchecks.io or similar). Leave unset to skip.
#ZYN_WATCH_PING_URL=<PUT PING URL HERE>
EOF
  echo "wrote /etc/zyn/watchdog.env (placeholders for the token and chat id)"
else
  echo "/etc/zyn/watchdog.env exists; left as it is (targets are NOT regenerated)"
fi
chmod 600 /etc/zyn/alerts.env /etc/zyn/alertd.env /etc/zyn/watchdog.env /etc/zyn/watch.key

cat > /etc/systemd/system/zyn-alertd.service <<'EOF'
[Unit]
Description=Zyn alert relay (webhook posts to Telegram)
After=network-online.target

[Service]
EnvironmentFile=/etc/zyn/alertd.env
ExecStart=/usr/local/bin/zyn-alertd
Restart=always
RestartSec=5
DynamicUser=yes
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes

[Install]
WantedBy=multi-user.target
EOF

cat > /etc/systemd/system/zyn-watchdog.service <<'EOF'
[Unit]
Description=Zyn dead-man watcher (checks the other host)
After=network-online.target zyn-alertd.service zyn-watch-tunnel.service

[Service]
EnvironmentFile=/etc/zyn/watchdog.env
ExecStart=/usr/local/bin/zyn-watchdog
Restart=always
RestartSec=5
DynamicUser=yes
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes

[Install]
WantedBy=multi-user.target
EOF

cat > /etc/systemd/system/zyn-watch-tunnel.service <<EOF
[Unit]
Description=Loopback tunnel to the other host's health doors
After=network-online.target

[Service]
ExecStart=/usr/bin/ssh -N -o ExitOnForwardFailure=yes -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -o StrictHostKeyChecking=yes -i /etc/zyn/watch-tunnel.key $fwd ${peer_to}
Restart=always
RestartSec=10

[Install]
WantedBy=multi-user.target
EOF

cat > /etc/systemd/system/zyn-alert-tail@.service <<'EOF'
[Unit]
Description=Zyn alerts from the log of %i
After=zyn-alertd.service

[Service]
EnvironmentFile=/etc/zyn/alerts.env
ExecStart=/bin/sh -c 'journalctl -fu %i -n0 -o cat | /usr/local/bin/zyn-alertctl tail %i'
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
EOF

cat > /etc/systemd/system/zyn-alert-failed@.service <<'EOF'
[Unit]
Description=Say that %i failed

[Service]
Type=oneshot
EnvironmentFile=/etc/zyn/alerts.env
ExecStart=/usr/local/bin/zyn-alertctl send %i FAILED "systemd gave up on the unit (start limit or repeated failures)"
EOF

# Every zyn-* service gets the alert env, OnFailure, and (where it has one) a health door.
for f in /etc/systemd/system/zyn-*.service; do
  u=$(basename "$f" .service)
  case $u in zyn-alertd|zyn-watchdog|zyn-watch-tunnel|zyn-alert-failed@|zyn-alert-tail@) continue ;; esac
  mkdir -p "/etc/systemd/system/$u.service.d"
  {
    echo "[Unit]"
    echo "OnFailure=zyn-alert-failed@%n.service"
    echo "[Service]"
    echo "EnvironmentFile=-/etc/zyn/alerts.env"
    port=$(door_of "$u")
    [ -n "$port" ] && echo "Environment=ZYN_HEALTH_LISTEN=127.0.0.1:$port"
  } > "/etc/systemd/system/$u.service.d/alerts.conf"
  echo "  alert drop-in for $u${port:+ (health door $port)}"
done
systemctl daemon-reload

# The rule, checked on what is now on this host.
bad=0
for f in /etc/systemd/system/zyn-*.service /etc/systemd/system/zyn-*.service.d/*.conf; do
  case $f in */zyn-alertd.service|*/zyn-watchdog.service) continue ;; esac
  if grep -qE 'alertd\.env|watchdog\.env' "$f"; then echo "FAIL: $f loads a daemon-only env file" >&2; bad=1; fi
done
if grep -qE 'TOKEN|CHAT' /etc/zyn/alerts.env; then echo "FAIL: /etc/zyn/alerts.env holds the bot token or chat id" >&2; bad=1; fi
[ "$bad" = 0 ] || exit 1
echo "check ok: only zyn-alertd and zyn-watchdog can see the bot token"
echo "installed. Next: edit the placeholders in /etc/zyn/alertd.env and /etc/zyn/watchdog.env, put the tunnel key at /etc/zyn/watch-tunnel.key, then run: ops/alerts-setup.sh start $host"
REMOTE
  ;;

start)
  ssh_to 'bash -s' <<'REMOTE'
set -euo pipefail
if grep -l '<PUT' /etc/zyn/alertd.env /etc/zyn/watchdog.env 2>/dev/null; then
  echo "a <PUT ... HERE> placeholder is still in the file(s) above; fill it in on this host first." >&2; exit 1
fi
[ -f /etc/zyn/watch-tunnel.key ] || { echo "/etc/zyn/watch-tunnel.key is missing (see RUNBOOK: Alerts)" >&2; exit 1; }
systemctl enable --now zyn-alertd zyn-watch-tunnel zyn-watchdog
systemctl enable --now zyn-alert-tail@zyn-custodian 2>/dev/null || echo "(no zyn-custodian log to tail here, or the unit has another name)"
# The services pick up their drop-ins on their next restart. Restart them at a time of your choosing:
echo "restart the units that should alert (their drop-ins are installed):"
ls /etc/systemd/system/zyn-*.service.d/alerts.conf | sed 's#.*/\(zyn-[^/]*\)\.service\.d/.*#  systemctl restart \1#'
REMOTE
  ;;

verify)
  ssh_to 'bash -s' <<'REMOTE'
bad=0
for f in /etc/systemd/system/zyn-*.service /etc/systemd/system/zyn-*.service.d/*.conf; do
  case $f in */zyn-alertd.service|*/zyn-watchdog.service) continue ;; esac
  grep -qE 'alertd\.env|watchdog\.env' "$f" && { echo "FAIL: $f loads a daemon-only env file"; bad=1; }
done
grep -qE 'TOKEN|CHAT' /etc/zyn/alerts.env && { echo "FAIL: alerts.env holds the bot token or chat id"; bad=1; }
[ "$bad" = 0 ] && echo "ok: only zyn-alertd and zyn-watchdog can see the bot token"
exit $bad
REMOTE
  ;;

test)
  ssh_to 'bash -s' <<'REMOTE'
set -a; . /etc/zyn/alerts.env; set +a
/usr/local/bin/zyn-alertctl send alert-test TEST "this is a test from $(hostname); if you can read it, the relay and Telegram work"
curl -s -m 5 http://127.0.0.1:8498/health; echo
REMOTE
  ;;

status)
  ssh_to 'systemctl --no-pager --lines=0 status zyn-alertd zyn-watchdog zyn-watch-tunnel; journalctl -u zyn-watchdog -n 15 --no-pager -o cat; curl -s -m 5 http://127.0.0.1:8498/health; echo; curl -s -m 5 -H "X-Zyn-Watch-Key: $(cat /etc/zyn/watch.key)" http://127.0.0.1:8496/heartbeat; echo'
  ;;
*) echo "unknown command $cmd" >&2; exit 2 ;;
esac
