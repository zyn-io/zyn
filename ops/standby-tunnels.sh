#!/usr/bin/env bash
# The standby's own custody tunnels (RUNBOOK §5h-quater). Run ON THE STANDBY.
#
# The custody tunnels all end on the primary sequencer today (§5h): custodians
# dial in to it (reverse tunnels), and it dials out to Hetzner's share. A
# standby promoted without tunnels of its own can neither anchor nor pay. This
# keeps a second set ready on the standby and **idle until promotion**, so two
# coordinators never reach the custodians at once:
#
#   reverse (a custodian dials in): the custodian's tunnel key is in this box's
#     authorized_keys, forward-only, with its listen pinned to the dead port 9.
#     It authenticates and can forward nothing. --up rewrites that one option
#     to the custodian's real port. The custodian's own standby tunnel unit
#     stays stopped until its operator has checked the handoff (CUSTODIAN.md).
#   forward (this box dials out, e.g. to Hetzner's share 01): an ssh -L unit
#     with its own key and the far host key pinned, installed and not started.
#     On the far host the key is authorized idle too (permitopen to the dead
#     port 9); the far host's operator switches it to the share's port only
#     after checking the handoff, as the reverse custodians do. --up starts it.
#
# Entries are matched by the KEY (type and base64), never by comment: a second
# line for the same key, under any comment and with any options, is removed by
# every rewrite and makes --check-idle fail. --check-idle also tries each
# forward for real (ssh -W): the far host must refuse it.
#
#   ops/standby-tunnels.sh --env <file> --install      write idle lines and units; start nothing
#   ops/standby-tunnels.sh --env <file> --check-idle   exit 1 unless every tunnel is idle
#   ops/standby-tunnels.sh --env <file> --up           go live (after the handoff is published)
#   ops/standby-tunnels.sh --env <file> --down         back to idle (failing back)
#   ops/standby-tunnels.sh --env <file> --status
#
# <file> (mode 600):
#   ZYN_STANDBY_REVERSE   "<index>:<port>:<custodian tunnel .pub>:<comment> …"
#   ZYN_STANDBY_FORWARD   "<index>:<local port>:<user@host>:<remote port>:<key file>:<known_hosts file>[:<ssh port>] …"
#   ZYN_STANDBY_TUNNEL_USER       the account reverse tunnels log in as (zyn-tunnel)
#   ZYN_STANDBY_AUTHORIZED_KEYS   its authorized_keys (default ~<user>/.ssh/authorized_keys)
#   ZYN_STANDBY_THRESHOLD         custodians needed to sign (2)
#   ZYN_STANDBY_WAIT              seconds --up waits for custodians to connect (120)
#   ZYN_STANDBY_UNIT_DIR          where forward units go (/etc/systemd/system)
#   ZYN_STANDBY_SYSTEMCTL         systemctl (a stub for rehearsals)
#   ZYN_STANDBY_ALLOW_UNREACHABLE=yes   --check-idle passes a forward whose far host
#                                 does not answer (loudly). Default: that fails
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
env_file="" action=""
while [ $# -gt 0 ]; do
  case "$1" in
    --env) env_file=${2:-}; shift 2 ;;
    --install|--check-idle|--up|--down|--status) action=${1#--}; shift ;;
    -h|--help) sed -n '2,36p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
[ -n "$env_file" ] && [ -n "$action" ] || { echo "usage: $0 --env <file> --install|--check-idle|--up|--down|--status" >&2; exit 2; }
perm=$(stat -c %a "$env_file" 2>/dev/null || stat -f %Lp "$env_file")
case "$perm" in 600|400) ;; *) echo "$env_file is mode $perm; make it 600" >&2; exit 2 ;; esac
# shellcheck disable=SC1090
. "$env_file"
die() { echo "standby-tunnels: $*" >&2; exit 1; }
user=${ZYN_STANDBY_TUNNEL_USER:-zyn-tunnel}
ak=${ZYN_STANDBY_AUTHORIZED_KEYS:-$(eval echo "~$user")/.ssh/authorized_keys}
threshold=${ZYN_STANDBY_THRESHOLD:-2}
wait_secs=${ZYN_STANDBY_WAIT:-120}
unit_dir=${ZYN_STANDBY_UNIT_DIR:-/etc/systemd/system}
sc=${ZYN_STANDBY_SYSTEMCTL:-systemctl}
line_for() { "$here/custodian/tunnel-key-line.sh" "$@"; }
listening() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }
mode_of() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"; }

reverse=(${ZYN_STANDBY_REVERSE:-}) forward=(${ZYN_STANDBY_FORWARD:-})
[ ${#reverse[@]} -gt 0 ] || [ ${#forward[@]} -gt 0 ] || die "ZYN_STANDBY_REVERSE and ZYN_STANDBY_FORWARD are both empty"
for r in ${reverse[@]+"${reverse[@]}"}; do
  IFS=: read -r idx port pub comment <<< "$r"
  [[ $idx =~ ^[0-9]+$ ]] && [[ $port =~ ^[0-9]+$ ]] && [ -n "$comment" ] || die "bad ZYN_STANDBY_REVERSE entry: $r"
  [ -r "$pub" ] || die "cannot read $pub"
done
for f in ${forward[@]+"${forward[@]}"}; do
  IFS=: read -r idx lport hostspec rport key kh sshport <<< "$f"
  [[ $idx =~ ^[0-9]+$ ]] && [[ $lport =~ ^[0-9]+$ ]] && [[ $rport =~ ^[0-9]+$ ]] && [[ $hostspec == *@* ]] && [[ ${sshport:-22} =~ ^[0-9]+$ ]] || die "bad ZYN_STANDBY_FORWARD entry: $f"
done

# authorized_keys, read the way sshd reads it: a trailing \r dropped, blank
# and # lines skipped, then either "<type> <base64> …" or "<options> <type>
# <base64> …", where the options end at the first space or tab outside double
# quotes (a backslash escapes the next character). Fields split on any run of
# spaces and tabs. A line that is neither is unparseable: --check-idle fails
# on it, and rewrites keep it untouched.
#   mode=match  print the lines carrying key type kt and base64 kb
#   mode=drop   print every line except those
#   mode=bad    print the unparseable lines
AK_AWK='
function parse(line,   n, a, i, c, q, rest) {
  T = ""; B = ""
  if (line ~ /^[ \t]*(#|$)/) return "skip"
  sub(/^[ \t]+/, "", line)
  n = split(line, a, /[ \t]+/)
  if (a[1] ~ KT) { if (n >= 2 && a[2] != "") { T = a[1]; B = a[2]; return "ok" } return "bad" }
  q = 0
  for (i = 1; i <= length(line); i++) {
    c = substr(line, i, 1)
    if (c == "\\") { i++; continue }
    if (c == "\"") q = !q
    else if (!q && (c == " " || c == "\t")) break
  }
  if (q || i > length(line)) return "bad"
  rest = substr(line, i + 1); sub(/^[ \t]+/, "", rest)
  n = split(rest, a, /[ \t]+/)
  if (a[1] ~ KT && n >= 2 && a[2] != "") { T = a[1]; B = a[2]; return "ok" }
  return "bad"
}
BEGIN { KT = "^(ssh-ed25519|ssh-rsa|ssh-dss|ecdsa-sha2-nistp(256|384|521)|sk-ssh-ed25519@openssh[.]com|sk-ecdsa-sha2-nistp256@openssh[.]com)$" }
{
  line = $0; sub(/\r$/, "", line)
  r = parse(line)
  hit = (r == "ok" && T == kt && B == kb)
  if (mode == "match" && hit) print line
  else if (mode == "drop" && !hit) print $0
  else if (mode == "bad" && r == "bad") print line
}'
ak_awk() { local mode=$1 kt=${2:-} kb=${3:-} file=${4:-$ak}; awk -v mode="$mode" -v kt="$kt" -v kb="$kb" "$AK_AWK" "$file" 2>/dev/null; }
# The key type and base64 of a .pub file.
key_of() { awk '{print $1, $2; exit}' "$1"; }
# Lines of authorized_keys that carry this key, whatever their options, spacing or comment.
lines_with() { local t b; read -r t b <<< "$(key_of "$1")"; ak_awk match "$t" "$b"; }

# set_lines idle|live: rewrite this box's authorized_keys lines for the
# custodians' standby keys, keeping every other line. Every line that carries
# one of those keys is removed first, whatever its comment or options.
set_lines() {
  local want=$1 tmp new
  mkdir -p "$(dirname "$ak")"; [ -f "$ak" ] || { : > "$ak"; chmod 600 "$ak"; }
  tmp=$(mktemp "$ak.XXXXXX")
  cp -p "$ak" "$tmp"
  for r in ${reverse[@]+"${reverse[@]}"}; do
    IFS=: read -r idx port pub comment <<< "$r"
    if [ "$want" = live ]; then new=$(line_for "$pub" "$port" "$comment"); else new=$(line_for --idle "$pub" "$port" "$comment"); fi
    read -r kt kb <<< "$(key_of "$pub")"
    ak_awk drop "$kt" "$kb" "$tmp" > "$tmp.n"
    printf '%s\n' "$new" >> "$tmp.n"
    mv "$tmp.n" "$tmp"
  done
  if ! cmp -s "$tmp" "$ak"; then
    [ -f "$ak.bak-standby" ] || cp -p "$ak" "$ak.bak-standby"
    chmod 600 "$tmp"; mv "$tmp" "$ak"
  else
    rm -f "$tmp"
  fi
}

state_of() {  # reverse entry <pub> <port> <comment>: idle, live, absent, duplicated or altered
  local pub=$1 port=$2 comment=$3 l n
  l=$(lines_with "$pub")
  n=$(printf '%s' "$l" | grep -c . || true)
  if [ "$n" = 0 ]; then echo absent
  elif [ "$n" -gt 1 ]; then echo "duplicated ($n lines carry this key)"
  elif [ "$l" = "$(line_for --idle "$pub" "$port" "$comment")" ]; then echo idle
  elif [ "$l" = "$(line_for "$pub" "$port" "$comment")" ]; then echo live
  else echo "altered (options are not the idle set)"
  fi
}

# probe_forward <entry>: open the forward once, for real, with ssh -W. The far
# host refusing the channel is the idle answer.
probe_forward() {
  local idx lport hostspec rport key kh sshport out pid i
  IFS=: read -r idx lport hostspec rport key kh sshport <<< "$1"
  out=$(mktemp)
  ssh -o BatchMode=yes -o IdentitiesOnly=yes -i "$key" -o StrictHostKeyChecking=yes -o UserKnownHostsFile="$kh" \
      -o GlobalKnownHostsFile=/dev/null -o ConnectTimeout=10 -p "${sshport:-22}" -W "127.0.0.1:$rport" "$hostspec" \
      < /dev/null > /dev/null 2> "$out" &
  pid=$!
  for i in $(seq 1 30); do kill -0 "$pid" 2>/dev/null || break; sleep 0.5; done
  if kill -0 "$pid" 2>/dev/null; then kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; rm -f "$out"; echo open; return; fi
  wait "$pid" 2>/dev/null && { rm -f "$out"; echo open; return; }
  if grep -qiE 'administratively prohibited|open failed' "$out"; then echo refused
  elif grep -qiE 'connect to (host|address)|could not resolve|timed out|No route|refused' "$out"; then echo unreachable
  else echo "unknown: $(tr '\n' ' ' < "$out")"
  fi
  rm -f "$out"
}

unit_name() { echo "zyn-standby-forward-$1.service"; }

write_unit() {
  local idx=$1 lport=$2 hostspec=$3 rport=$4 key=$5 kh=$6 sshp=$7 u
  u="$unit_dir/$(unit_name "$idx")"
  cat > "$u.tmp" <<EOF
# Written by ops/standby-tunnels.sh: the standby's forward to custodian share $idx.
# Installed stopped; --up starts it, --down stops it. Never enable it at boot.
[Unit]
Description=Standby custody forward to share $idx ($hostspec)
After=network-online.target

[Service]
Type=simple
ExecStart=/usr/bin/ssh -N -T -o BatchMode=yes -o IdentitiesOnly=yes -o IdentityFile=$key -o StrictHostKeyChecking=yes -o UserKnownHostsFile=$kh -o GlobalKnownHostsFile=/dev/null -o ExitOnForwardFailure=yes -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -o ForwardAgent=no -p $sshp -L 127.0.0.1:$lport:127.0.0.1:$rport $hostspec
Restart=always
RestartSec=20
NoNewPrivileges=yes
EOF
  mv "$u.tmp" "$u"
}

case "$action" in
install)
  for f in ${forward[@]+"${forward[@]}"}; do
    IFS=: read -r idx lport hostspec rport key kh sshport <<< "$f"
    [ -r "$key" ] || die "cannot read $key (ssh-keygen -t ed25519 -N '' -f $key)"
    [ "$(mode_of "$key")" = 600 ] || die "$key is mode $(mode_of "$key"); 600"
    [ -s "$kh" ] || die "$kh is empty: pin the far host key (ssh-keyscan, then compare its fingerprint by voice)"
    [ "$(grep -cvE '^\s*(#|$)' "$kh")" -ge 1 ] || die "$kh holds no host key"
    write_unit "$idx" "$lport" "$hostspec" "$rport" "$key" "$kh" "${sshport:-22}"
    kb=$(cut -d' ' -f1-2 "$key.pub" 2>/dev/null || echo "<$key.pub>")
    echo "  share $idx: $(unit_name "$idx") written, not started. On the far host, authorize this line NOW (idle):"
    printf '    restrict,port-forwarding,command="/bin/false",permitopen="127.0.0.1:9",permitlisten="127.0.0.1:9" %s zyn-standby-forward-%s\n' "$kb" "$idx"
    echo "    and only at a promotion, after checking the handoff, the far host's operator replaces it with:"
    printf '    restrict,port-forwarding,command="/bin/false",permitopen="127.0.0.1:%s",permitlisten="127.0.0.1:9" %s zyn-standby-forward-%s\n' "$rport" "$kb" "$idx"
  done
  [ ${#forward[@]} = 0 ] || "$sc" daemon-reload
  set_lines idle
  for r in ${reverse[@]+"${reverse[@]}"}; do IFS=: read -r idx port pub comment <<< "$r"; echo "  share $idx: $comment authorized idle (port 9) in $ak"; done
  echo "installed, idle. --check-idle confirms it; --up goes live after a promotion"
  ;;
check-idle)
  bad=0
  unparsed=$(ak_awk bad)
  if [ -n "$unparsed" ]; then
    echo "  $ak has line(s) this cannot parse, so it cannot tell what they allow:"
    printf '%s\n' "$unparsed" | sed -E 's/(ssh|ecdsa|sk)-[^ ]+ [A-Za-z0-9+\/=]+/<key>/; s/^/    /'
    bad=1
  fi
  for r in ${reverse[@]+"${reverse[@]}"}; do
    IFS=: read -r idx port pub comment <<< "$r"
    s=$(state_of "$pub" "$port" "$comment")
    [ "$s" = idle ] || { echo "  share $idx: $comment is $s, not idle"; bad=1; }
    listening "$port" && { echo "  share $idx: something already listens on 127.0.0.1:$port"; bad=1; }
  done
  for f in ${forward[@]+"${forward[@]}"}; do
    IFS=: read -r idx lport _ <<< "$f"
    "$sc" is-active --quiet "$(unit_name "$idx")" 2>/dev/null && { echo "  share $idx: $(unit_name "$idx") is running"; bad=1; }
    listening "$lport" && { echo "  share $idx: something already listens on 127.0.0.1:$lport"; bad=1; }
    p=$(probe_forward "$f")
    case "$p" in
      refused) echo "  share $idx: the far host refuses this box's forward (idle)" ;;
      unreachable)
        # Only a refusal from the far host proves its line is idle. One that
        # does not answer could open the forward the moment it does.
        if [ "${ZYN_STANDBY_ALLOW_UNREACHABLE:-}" = yes ]; then
          echo "  !! share $idx: the far host does not answer. ITS LINE IS NOT CHECKED (ZYN_STANDBY_ALLOW_UNREACHABLE=yes)."
          echo "  !! Its operator must confirm the standby's key there is idle (permitopen 127.0.0.1:9) before it answers again."
        else
          echo "  share $idx: the far host does not answer, so it cannot be shown to refuse this box's forward"
          echo "    (if it is down for good: ZYN_STANDBY_ALLOW_UNREACHABLE=yes, and its operator confirms its line by hand)"
          bad=1
        fi ;;
      open) echo "  share $idx: the far host OPENS this box's forward: its line is live before a promotion"; bad=1 ;;
      *) echo "  share $idx: cannot tell whether the forward is refused ($p)"; bad=1 ;;
    esac
  done
  [ $bad = 0 ] || die "the standby's custody tunnels are not idle: this box may already reach custodians"
  echo "  ok  the standby's custody tunnels are idle (${#reverse[@]} reverse, ${#forward[@]} forward)"
  ;;
up)
  set_lines live
  for f in ${forward[@]+"${forward[@]}"}; do IFS=: read -r idx _ <<< "$f"; "$sc" start "$(unit_name "$idx")"; done
  echo "  tunnels live: custodians' standby keys may now listen on their ports; forwards started"
  ports=()
  for r in ${reverse[@]+"${reverse[@]}"}; do IFS=: read -r idx port _ <<< "$r"; ports+=("$idx:$port"); done
  total=$(( ${#ports[@]} + ${#forward[@]} ))
  deadline=$(( $(date +%s) + wait_secs ))
  while :; do
    up=0 missing=""
    for p in ${ports[@]+"${ports[@]}"}; do if listening "${p#*:}"; then up=$((up + 1)); else missing="$missing ${p%%:*}"; fi; done
    # A forward's local listener says nothing: the far host may still refuse it.
    for f in ${forward[@]+"${forward[@]}"}; do
      IFS=: read -r idx _ <<< "$f"
      if [ "$(probe_forward "$f")" = open ]; then up=$((up + 1)); else missing="$missing $idx"; fi
    done
    [ "$up" -ge "$total" ] && break
    [ "$(date +%s)" -ge "$deadline" ] && break
    sleep 2
  done
  echo "  $up of $total custodian share(s) reachable here${missing:+; waiting for share(s):$missing}"
  if [ "$up" -lt "$threshold" ]; then
    echo "  fewer than $threshold: the new node can neither anchor nor pay yet. Each custodian's operator checks"
    echo "  the handoff, switches ZYN_CUSTODY_COORDINATORS and starts its standby tunnel (CUSTODIAN.md)"
    exit 3
  fi
  ;;
down)
  for f in ${forward[@]+"${forward[@]}"}; do IFS=: read -r idx _ <<< "$f"; "$sc" stop "$(unit_name "$idx")" 2>/dev/null || true; done
  set_lines idle
  # authorized_keys is read at login, so a session already open keeps its
  # forward: end the sshd session that holds each custodian's port.
  for r in ${reverse[@]+"${reverse[@]}"}; do
    IFS=: read -r idx port _ <<< "$r"
    pids=$( (lsof -nP -iTCP@127.0.0.1:"$port" -sTCP:LISTEN -t 2>/dev/null || ss -tlnpH "sport = :$port" 2>/dev/null | grep -o 'pid=[0-9]*' | cut -d= -f2) | sort -u || true)
    for pid in $pids; do
      case "$(ps -o comm= -p "$pid" 2>/dev/null)" in *sshd*) kill "$pid" 2>/dev/null && echo "  share $idx: ended the session holding 127.0.0.1:$port" ;; esac
    done
  done
  echo "  back to idle: reverse keys pinned to port 9, sessions on their ports ended, forwards stopped"
  ;;
status)
  for r in ${reverse[@]+"${reverse[@]}"}; do
    IFS=: read -r idx port pub comment <<< "$r"
    echo "  share $idx  reverse  $comment  $(state_of "$pub" "$port" "$comment")  127.0.0.1:$port $(listening "$port" && echo connected || echo 'not connected')"
  done
  for f in ${forward[@]+"${forward[@]}"}; do
    IFS=: read -r idx lport hostspec _ <<< "$f"
    echo "  share $idx  forward  $hostspec  $("$sc" is-active "$(unit_name "$idx")" 2>/dev/null || true)  127.0.0.1:$lport $(listening "$lport" && echo listening || echo 'not listening'); far host: $(probe_forward "$f")"
  done
  ;;
esac
