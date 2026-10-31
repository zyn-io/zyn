#!/usr/bin/env bash
# Host hardening (DECISIONS §194): the 2-of-3 vault must need two machines.
#
#   cd /Users/tobiasd/Downloads/zyn-harden-wt && ops/harden-hosts.sh
#
# On 31 Oct one machine reached two shares: Hetzner (share 8212) held a
# passwordless key the Windows box accepted as its admin (share 03 lives in
# its WSL), and the Windows and Air tunnel keys could run any command as root
# on Hetzner. This script:
#
#   1. removes `hetzner-to-windows` from Windows (by key and by comment) and
#      deletes its private half on Hetzner (you still reach Windows through
#      Hetzner with your own key: ssh -J root@168.119.53.39 -p 2222
#      tobia@127.0.0.1); Windows sshd becomes key-only;
#   2. pins every tunnel key on Hetzner and Contabo to forwarding only
#      (restrict,port-forwarding,command="/bin/false"), after proving that
#      option set on each host with a throwaway key; then drops every tunnel
#      once so it reconnects under the new options, and puts the old file
#      back if one does not return in 90 s or a forward is refused; removes
#      `zebra-state-transfer` from Contabo;
#   3. gives this Mac's launchd tunnels their own forwarding-only key, so the
#      admin key (~/.ssh/id_ed25519) can take a passphrase;
#   4. Hetzner: key-only SSH, a firewall for the ports it serves, fail2ban,
#      and the pre-sealing mainnet journals out of the mirror's served folder;
#   5. chmod 600 on a world-readable signer backup in the Windows box's WSL;
#   6. (optional) reboots Hetzner for its pending kernel and checks every unit
#      and tunnel comes back;
#   and, once the Mac's tunnels have their own key, offers to put a passphrase
#   on your admin key.
#
# What it cannot fix: Contabo, as coordinator, reaches all three shares by
# design, and custodians sign what the coordinator sends (CU-1). Until the
# custodian spend policy ships, root on Contabo is still enough.
#
# Every step shows what it changes and asks (y/N); "n" skips that step only.
# Every file it rewrites is kept beside itself as <name>.bak-<date>.
set -euo pipefail

stamp=$(date +%Y%m%d-%H%M%S)
ssh_opts=(-o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=4 -o BatchMode=yes)
hetzner=root@168.119.53.39
contabo=root@95.111.240.24
windows=${WINDOWS:-tobia@192.168.1.21}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Tunnel keys by comment, per host; every one of them is started with ssh -N.
hetzner_tunnels="zyn-signer3-tunnel zyn-signer2-air contabo-to-hetzner-mirror oracle-signer-tunnel air-signer-tunnel zyn-mac-tunnel"
contabo_tunnels="mac-custody-tunnel win-custody-tunnel air-custody-tunnel hetzner-object-tunnel zyn-mac-tunnel"
contabo_drop="zebra-state-transfer"
hetzner_to_windows_fp=SHA256:qti9kV87x0G7UhJ6ZmbhMRNsY5SIXCMVlnrpuKqkayg   # seen on Windows, 31 Oct
hetzner_public_ports="22 18233 8098"   # sshd, testnet Zebra p2p, testnet lightd (the mirror, 8181, is reached through tunnels)

ask() {
  if [ "${YES:-}" = 1 ]; then echo "== $1"; return 0; fi
  local a
  read -r -p "$1 -- go? [y/N] " a
  [ "$a" = y ] || { echo "   skipped"; return 1; }
}
rsh() { local host=$1; shift; ssh "${ssh_opts[@]}" "$host" bash -s -- "$@"; }
wsl() { ssh "${ssh_opts[@]}" "$windows" wsl -d zyn -u root -- bash -s -- "$@"; }
# A PowerShell script on the Windows box, passed encoded so cmd cannot mangle it.
winps() {
  local enc
  enc=$(printf '%s' "$1" | iconv -t UTF-16LE | base64 | tr -d '\n')
  ssh "${ssh_opts[@]}" "$windows" powershell -NoProfile -NonInteractive -EncodedCommand "$enc"
}

# rewrite_keys <in> <out> <restrict comments> <drop comments> [<extra line> [<overrides>]]:
# tunnel keys keep only their permitopen/permitlisten options behind
# restrict,port-forwarding,command="/bin/false"; dropped keys go; the rest stay.
rewrite_keys() {
  python3 - "$@" <<'PY'
import re, sys
src, dst, restrict, drop = sys.argv[1], sys.argv[2], set(sys.argv[3].split()), set(sys.argv[4].split())
extra = sys.argv[5] if len(sys.argv) > 5 else ""
# "comment permit,permit" per line: the forwards a key gets, replacing its own.
overrides = {l.split()[0]: l.split()[1].split(',') for l in (sys.argv[6] if len(sys.argv) > 6 else '').splitlines() if l.strip()}
key = re.compile(r'^(?:(?P<opts>(?:[^\s"]|"[^"]*")+)\s+)?(?P<kt>(?:ssh|ecdsa|sk)-\S+)\s+(?P<blob>\S+)(?:\s+(?P<c>.*))?$')
out = []
for line in open(src).read().splitlines():
    m = key.match(line.strip())
    if not m:
        out.append(line); continue
    c = (m['c'] or '').strip()
    if c in drop:
        continue
    if c in restrict:
        parts = re.findall(r'(?:[^,"]|"[^"]*")+', m['opts'] or '')
        permits = overrides.get(c) or [p for p in parts if p.startswith(('permitopen=', 'permitlisten='))]
        # No permit means any: a key that forwards nothing one way gets a dead
        # port (discard, 9) that way, so it cannot reach another loopback
        # service, or take a custodian's port while that custodian is away.
        for kind in ('permitopen', 'permitlisten'):
            if not any(p.startswith(kind + '=') for p in permits):
                permits.append(f'{kind}="127.0.0.1:9"')
        line = ','.join(['restrict', 'port-forwarding', 'command="/bin/false"'] + permits) + f" {m['kt']} {m['blob']} {c}"
    out.append(line)
if extra and not any(extra.split()[-1] == l.split()[-1] for l in out if l.strip()):
    out.append(extra)
open(dst, 'w').write('\n'.join(out) + '\n')
PY
}
# push_lines <host> <">" or ">>"> <text>: write or append text to the host's
# authorized_keys through stdin, so no quote in an option meets a shell.
push_lines() {
  local host=$1 mode=$2 text=$3
  if [ "$mode" = ">>" ]; then
    rsh "$host" < <(printf 'cat >> ~/.ssh/authorized_keys <<"ZYNEOF"\n%s\nZYNEOF\n' "$text")
  else
    rsh "$host" < <(printf 'umask 077\ncat > ~/.ssh/authorized_keys.new <<"ZYNEOF"\n%s\nZYNEOF\nmv ~/.ssh/authorized_keys.new ~/.ssh/authorized_keys\n' "$text")
  fi
}
# The options and comment of each line, without the key itself.
show_keys() { sed -E 's/ (ssh|ecdsa|sk)-[^ ]+ [A-Za-z0-9+\/=]+/ <key>/' "$1"; }

# prove_forward_only <host>: a throwaway key with the new option set must
# carry a -R tunnel and must not run a command.
prove_forward_only() {
  local host=$1 k=$work/probe
  rm -f "$k" "$k.pub"; ssh-keygen -q -t ed25519 -N '' -C zyn-probe -f "$k"
  local line="restrict,port-forwarding,command=\"/bin/false\",permitopen=\"127.0.0.1:9\",permitlisten=\"127.0.0.1:18999\" $(cut -d' ' -f1-2 "$k.pub") zyn-probe"
  push_lines "$host" ">>" "$line"
  local ok=1
  if ssh -i "$k" -o IdentitiesOnly=yes "${ssh_opts[@]}" "$host" 'echo RAN' 2>/dev/null | grep -q RAN; then
    echo "   FAIL: the probe key ran a command"; ok=0
  fi
  ssh -i "$k" -o IdentitiesOnly=yes "${ssh_opts[@]}" -o ExitOnForwardFailure=yes -NT -R 127.0.0.1:18999:127.0.0.1:22 -L 127.0.0.1:18998:127.0.0.1:22 "$host" &
  local pid=$!; sleep 4
  if rsh "$host" <<<'ss -tlnH | grep -q "127.0.0.1:18999 "'; then echo "   probe tunnel carried"; else echo "   FAIL: the probe tunnel did not open"; ok=0; fi
  # A -L to a port the key does not list must be refused: sshd's banner must not come back through it.
  if nc -w 3 127.0.0.1 18998 </dev/null 2>/dev/null | head -c 7 | grep -q SSH; then echo "   FAIL: the probe reached a port it does not list"; ok=0; else echo "   an unlisted port is refused"; fi
  kill $pid 2>/dev/null || true; wait $pid 2>/dev/null || true
  rsh "$host" <<<'sed -i "/ zyn-probe$/d" ~/.ssh/authorized_keys'
  [ $ok = 1 ]
}

# The loopback ports sshd listens on for remote forwards (-R), as "addr pid"
# lines; the Air's custody tunnel (:8213) is left alone, since the Air may be
# asleep or may not restart its tunnel by itself, and its permits do not
# change in effect (it only listens).
tunnel_listeners() {
  rsh "$1" <<<'ss -tlnpH | awk "/sshd/ && \$4 ~ /^127\.0\.0\.1:/ && \$4 !~ /:22\$/ && \$4 !~ /:8213\$/ {match(\$0, /pid=[0-9]+/); print \$4, substr(\$0, RSTART+4, RLENGTH-4)}" | sort -u'
}
# reconnect_check <host>: every tunnel listening on the host is dropped, so
# its client reconnects now under the new options (each client is a
# systemd/launchd unit that restarts); any not back in 90 s fails.
reconnect_check() {
  local host=$1 listeners before now missing i
  listeners=$(tunnel_listeners "$host")
  [ -n "$listeners" ] || { echo "   no tunnel listens on $host"; return 0; }
  before=$(echo "$listeners" | cut -d' ' -f1 | sort -u)
  echo "   reconnecting every tunnel on $host: $(echo $before)"
  rsh "$host" $(echo "$listeners" | cut -d' ' -f2 | sort -u) <<<'kill "$@"'
  for i in $(seq 1 18); do
    sleep 5
    now=$(tunnel_listeners "$host" | cut -d' ' -f1 | sort -u)
    missing=$(comm -23 <(echo "$before") <(echo "$now"))
    [ -z "$missing" ] && { echo "   every tunnel came back"; return 0; }
  done
  echo "   NOT BACK after 90 s: $(echo $missing)"
  return 1
}
# forward_refused <where> <unit> <ports...>: open each local forward once
# and look for sshd's refusal in that tunnel's own log. <where> is a host,
# or "wsl" for the Windows box.
forward_refused() {
  local where=$1 unit=$2; shift 2
  local script="for p in $*; do timeout 3 bash -c \"exec 3<>/dev/tcp/127.0.0.1/\$p\" 2>/dev/null; done; sleep 2; journalctl -u $unit --since '-1 min' | grep -c 'administratively prohibited' || true"
  local n
  if [ "$where" = wsl ]; then n=$(wsl <<<"$script" 2>/dev/null | tr -d '\000\r' | tail -1); else n=$(rsh "$where" <<<"$script" | tail -1); fi
  [ "${n:-0}" = 0 ]
}

# lock_tunnels <host> <restrict comments> <drop comments> [<extra line> [<overrides>]]
lock_tunnels() {
  local host=$1 restrict=$2 drop=$3 extra=${4:-} overrides=${5:-}
  rsh "$host" <<<'cat ~/.ssh/authorized_keys' > "$work/ak.old"
  rewrite_keys "$work/ak.old" "$work/ak.new" "$restrict" "$drop" "$extra" "$overrides"
  echo "   before:"; show_keys "$work/ak.old" | sed 's/^/     /'
  echo "   after:";  show_keys "$work/ak.new" | sed 's/^/     /'
  if cmp -s "$work/ak.old" "$work/ak.new"; then echo "   already done"; return 0; fi
  ask "rewrite $host:~/.ssh/authorized_keys" || return 0
  echo "   proving the option set on $host with a throwaway key"
  prove_forward_only "$host" || { echo "   not applied: the probe failed" >&2; return 1; }
  rsh "$host" <<<"cp -p ~/.ssh/authorized_keys ~/.ssh/authorized_keys.bak-$stamp"
  push_lines "$host" ">" "$(cat "$work/ak.new")"
  ssh "${ssh_opts[@]}" "$host" true && echo "   your own login still works"
  if ! reconnect_check "$host"; then
    restore_keys "$host"; return 1
  fi
}
restore_keys() {
  rsh "$1" <<<"cp -p ~/.ssh/authorized_keys.bak-$stamp ~/.ssh/authorized_keys"
  echo "   RESTORED $1:~/.ssh/authorized_keys from .bak-$stamp; the old options are back" >&2
}

echo "== 1/6 Windows stops accepting Hetzner's key"
if winps 'Select-String -Quiet -Pattern "hetzner-to-windows" -Path "$env:ProgramData\ssh\administrators_authorized_keys","$env:USERPROFILE\.ssh\authorized_keys" -ErrorAction SilentlyContinue' | grep -q True; then
  echo "   hetzner-to-windows is authorized on $windows (admin); your Mac's key stays"
  if ask "remove hetzner-to-windows from Windows"; then
    # By the key itself as well as its comment: a copy under another comment goes too.
    # The key text comes from Hetzner, which this step distrusts, so it is
    # used only if it is an ed25519 key with the fingerprint recorded on
    # 31 Oct; otherwise the comment alone decides.
    hblob=$(rsh "$hetzner" <<<'cut -d" " -f2 ~/.ssh/id_ed25519.pub 2>/dev/null' || true)
    if ! [[ $hblob =~ ^AAAAC3NzaC1lZDI1NTE5AAAAI[A-Za-z0-9+/]{43}$ ]] ||
       [ "$(ssh-keygen -lf <(echo "ssh-ed25519 $hblob") 2>/dev/null | cut -d' ' -f2)" != "$hetzner_to_windows_fp" ]; then
      hblob=hetzner-to-windows
    fi
    winps "foreach (\$f in @(\"\$env:ProgramData\\ssh\\administrators_authorized_keys\", \"\$env:USERPROFILE\\.ssh\\authorized_keys\")) {
      if (Test-Path \$f) { \$l = @(Get-Content \$f); \$k = @(\$l | Where-Object { \$_ -notmatch 'hetzner-to-windows' -and -not \$_.Contains('$hblob') })
        if (\$k.Count -ne \$l.Count) { Copy-Item \$f \"\$f.bak-$stamp\"; Set-Content -Path \$f -Value \$k -Encoding ascii; \"   \${f}: removed\" } } }"
    if rsh "$hetzner" <<<'ssh -o BatchMode=yes -o ConnectTimeout=8 -o StrictHostKeyChecking=accept-new -p 2222 tobia@127.0.0.1 exit' 2>/dev/null; then
      echo "   FAIL: Hetzner still logs into Windows" >&2; exit 1
    fi
    echo "   Hetzner can no longer log into Windows"
    ssh -o BatchMode=yes -o ConnectTimeout=10 -o StrictHostKeyChecking=accept-new -J "$hetzner" -p 2222 tobia@127.0.0.1 'echo   your jump through Hetzner still works' || echo "   note: the jump through Hetzner did not answer (LAN access is unaffected)"
  fi
else
  echo "   already done"
fi
if rsh "$hetzner" <<<'test -f ~/.ssh/id_ed25519'; then
  ask "delete Hetzner's private key ~/.ssh/id_ed25519 (hetzner-to-windows; no unit uses it)" &&
    rsh "$hetzner" <<<'shred -u ~/.ssh/id_ed25519 && rm -f ~/.ssh/id_ed25519.pub && echo "   deleted"'
fi

echo "   Windows: key-only SSH (Hetzner:2222 reaches its sshd; a password there could be guessed from Hetzner)"
if winps '(Get-Content "$env:ProgramData\ssh\sshd_config") -match "^\s*PasswordAuthentication\s+no"' | grep -q .; then
  echo "   already key-only"
elif ask "Windows: PasswordAuthentication no in C:\ProgramData\ssh\sshd_config, restart sshd (your key login stays)"; then
  winps "\$c = \"\$env:ProgramData\\ssh\\sshd_config\"; Copy-Item \$c \"\$c.bak-$stamp\"
    \$l = @(Get-Content \$c | Where-Object { \$_ -notmatch '^\s*PasswordAuthentication\s' })
    Set-Content -Path \$c -Value (@('PasswordAuthentication no') + \$l) -Encoding ascii
    & \"\$env:WINDIR\\System32\\OpenSSH\\sshd.exe\" -t
    if (\$LASTEXITCODE -ne 0) { Copy-Item \"\$c.bak-$stamp\" \$c -Force; '   sshd -t refused it; restored'; exit 1 }
    Start-Process powershell -WindowStyle Hidden -ArgumentList '-NoProfile','-Command','Start-Sleep 2; Restart-Service sshd'
    '   sshd restarting'"
  sleep 12
  ssh "${ssh_opts[@]}" "$windows" 'echo   your key login to Windows still works' || echo "   WARN: no answer from Windows sshd yet; it has the backup sshd_config.bak-$stamp" >&2
fi

echo "== 2/6 Tunnel keys forward only"
[ -f ~/.ssh/zyn-mac-tunnel.pub ] || ssh-keygen -q -t ed25519 -N '' -C zyn-mac-tunnel -f ~/.ssh/zyn-mac-tunnel
mac_hetzner="restrict,port-forwarding,command=\"/bin/false\",permitopen=\"127.0.0.1:18232\",permitopen=\"127.0.0.1:8181\",permitlisten=\"127.0.0.1:9\" $(cut -d' ' -f1-2 ~/.ssh/zyn-mac-tunnel.pub) zyn-mac-tunnel"
mac_contabo="restrict,port-forwarding,command=\"/bin/false\",permitopen=\"127.0.0.1:8099\",permitopen=\"127.0.0.1:8097\",permitlisten=\"127.0.0.1:9\" $(cut -d' ' -f1-2 ~/.ssh/zyn-mac-tunnel.pub) zyn-mac-tunnel"
echo "   (each tunnel client is dropped once and must come back within 90 s, or the old file is put back;"
echo "    the Air's tunnels come back only if the Air is awake and its tunnels restart on their own)"
echo "-- Hetzner"
if lock_tunnels "$hetzner" "$hetzner_tunnels" "" "$mac_hetzner" && rsh "$hetzner" <<<"test -f ~/.ssh/authorized_keys.bak-$stamp"; then
  # The forwards into Hetzner that no listener shows: Contabo's -L to the
  # mirror and to custodian share 01, the Windows box's -L to the mirror.
  if forward_refused "$contabo" zyn-mirror-tunnel 8181 8212 && forward_refused wsl zyn-da-tunnel 8181; then
    echo "   Contabo's and the Windows box's forwards into Hetzner still open"
  else
    echo "   a forward into Hetzner is refused under the new options" >&2
    restore_keys "$hetzner"
  fi
fi
# Hetzner's object tunnel has no permits today; these are the three it opens.
contabo_overrides='hetzner-object-tunnel permitlisten="127.0.0.1:8500",permitlisten="127.0.0.1:8595",permitlisten="127.0.0.1:8593"'
echo "-- Contabo"; lock_tunnels "$contabo" "$contabo_tunnels" "$contabo_drop" "$mac_contabo" "$contabo_overrides" || echo "   Contabo's keys are as they were"
echo "   the Air's -L tunnels into Hetzner show no listener and are not checked here; if the Air's"
echo "   share stops answering, put back ~/.ssh/authorized_keys.bak-$stamp on Hetzner"

echo "== 3/6 This Mac's tunnels use zyn-mac-tunnel, not your admin key"
plists=$(grep -l 'id_ed25519<' ~/Library/LaunchAgents/dev.zyn.*.plist 2>/dev/null || true)
for h in "$hetzner" "$contabo"; do
  rsh "$h" <<<'grep -q " zyn-mac-tunnel$" ~/.ssh/authorized_keys' || { echo "   $h does not authorize zyn-mac-tunnel yet (step 2 skipped); leaving the tunnels as they are"; plists=""; }
done
if [ -n "$plists" ] && ask "point $(echo $plists | wc -w | tr -d ' ') launchd tunnel(s) at ~/.ssh/zyn-mac-tunnel"; then
  for p in $plists; do
    cp -p "$p" "$p.bak-$stamp"
    sed -i '' "s#$HOME/.ssh/id_ed25519<#$HOME/.ssh/zyn-mac-tunnel<#" "$p"
    launchctl bootout "gui/$(id -u)" "$p" 2>/dev/null || true
    launchctl bootstrap "gui/$(id -u)" "$p"
  done
  sleep 6
  ok=1
  for port in 18100 8097 18232 8181; do
    lsof -nP -iTCP:$port -sTCP:LISTEN >/dev/null || { echo "   localhost:$port not listening"; ok=0; }
  done
  # Through the tunnel, not just to it: the mirror and Zebra answer HTTP.
  for port in 8181 18232 18100; do
    [ "$(curl -s -m 5 -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port/")" != 000 ] || { echo "   nothing answers through localhost:$port"; ok=0; }
  done
  if [ $ok = 1 ]; then
    echo "   the Mac's tunnels carry under zyn-mac-tunnel"
  else
    for p in $plists; do
      cp -p "$p.bak-$stamp" "$p"
      launchctl bootout "gui/$(id -u)" "$p" 2>/dev/null || true
      launchctl bootstrap "gui/$(id -u)" "$p"
    done
    echo "   RESTORED the launchd tunnels to your admin key" >&2
  fi
fi

echo "== 4/6 Hetzner: key-only SSH, firewall, fail2ban"
rsh "$hetzner" <<<'sshd -T | grep -E "^(passwordauthentication|kbdinteractiveauthentication|permitrootlogin) "; ufw status | head -1; systemctl is-active fail2ban || true'
if ask "Hetzner: PasswordAuthentication no (drop-in 00-zyn-hardening.conf), reload sshd"; then
  rsh "$hetzner" <<'EOF'
f=/etc/ssh/sshd_config.d/00-zyn-hardening.conf
printf 'PasswordAuthentication no\nKbdInteractiveAuthentication no\nPermitRootLogin prohibit-password\n' > $f
if ! sshd -t; then rm -f $f; echo "   sshd -t refused it; removed, nothing reloaded" >&2; exit 1; fi
if ! sshd -T | grep -q "^passwordauthentication no$"; then rm -f $f; echo "   the drop-in does not take effect; removed" >&2; exit 1; fi
# Reload, never restart: a running sshd keeps every session and tunnel. With
# socket activation and no daemon running, the next connection reads it.
systemctl reload ssh 2>/dev/null || systemctl is-active --quiet ssh.socket
echo "   passwordauthentication no"
EOF
  ssh "${ssh_opts[@]}" "$hetzner" true && echo "   a new login still works"
fi
echo "   public listeners on Hetzner now (the firewall keeps: $hetzner_public_ports):"
rsh "$hetzner" <<<'ss -tlnH | awk "{print \$4}" | grep -v "^127\.\|^\[::1\]" | sed "s/.*://" | sort -un | tr "\n" " "; echo'
if ask "Hetzner: ufw default-deny incoming, allow $hetzner_public_ports"; then
  rsh "$hetzner" $hetzner_public_ports <<'EOF'
ufw default deny incoming >/dev/null; ufw default allow outgoing >/dev/null
for p in "$@"; do ufw allow "$p/tcp" >/dev/null; done
ufw --force enable
ufw status | sed 's/^/   /'
EOF
  ssh "${ssh_opts[@]}" "$hetzner" true && echo "   a new login still works"
fi
if ask "Hetzner: install fail2ban (sshd jail; Contabo's address and your home address never banned)"; then
  rsh "$hetzner" <<'EOF'
DEBIAN_FRONTEND=noninteractive apt-get install -y -q fail2ban >/dev/null
# The address this session comes from is the one the Mac, the Air and the
# Windows box share at home; banning it would cut two shares and the admin.
home=${SSH_CLIENT%% *}
printf '[DEFAULT]\nignoreip = 127.0.0.1/8 ::1 95.111.240.24 %s\nbantime = 10m\nfindtime = 10m\nmaxretry = 10\n\n[sshd]\nenabled = true\n' "$home" > /etc/fail2ban/jail.d/zyn.local
echo "   never banned: Contabo, $home"
systemctl enable --now fail2ban >/dev/null 2>&1; systemctl restart fail2ban; sleep 2
fail2ban-client status sshd | sed 's/^/   /'
EOF
fi

echo "   the pre-sealing mainnet AMM journals (plaintext, before 17 Sep) out of the mirror's served folder"
if rsh "$hetzner" <<<'test -d /var/zyn/mirror/chain-26460-amm-retired-20260922'; then
  ask "Hetzner: move /var/zyn/mirror/chain-26460-amm-retired-20260922 to /var/zyn/archive (root only)" &&
    rsh "$hetzner" <<'EOF'
install -d -m 700 /var/zyn/archive
mv /var/zyn/mirror/chain-26460-amm-retired-20260922 /var/zyn/archive/
echo "   moved; the mirror serves: $(ls /var/zyn/mirror | tr "\n" " ")"
EOF
else
  echo "   already done"
fi

echo "== 5/6 Windows WSL: the signer backup is not world-readable"
if wsl <<<'stat -c %a /etc/zyn/zyn-signer.env.bak' 2>/dev/null | tr -d '\000\r' | grep -qv '^600$'; then
  ask "chmod 600 /etc/zyn/zyn-signer.env.bak in WSL" && wsl <<<'chmod 600 /etc/zyn/zyn-signer.env.bak && echo "   done"'
else
  echo "   already done"
fi

echo "== 6/6 Hetzner reboot for the pending kernel (optional)"
if rsh "$hetzner" <<<'test -f /var/run/reboot-required'; then
  rsh "$hetzner" <<<'systemctl list-units --type=service --state=running --no-legend | awk "{print \$1}" | grep -E "^zyn|^zynscan" | while read u; do [ "$(systemctl is-enabled $u)" = enabled ] || echo "   WARN: $u is running but not enabled; it will not come back"; done'
  if ask "reboot Hetzner now (testnet sequencer, custodian 8212 and the treasury custodian are down ~2 minutes)"; then
    before=$(rsh "$hetzner" <<<'systemctl list-units --type=service --state=running --no-legend | awk "{print \$1}" | grep -E "^zyn|^zynscan" | sort')
    rsh "$hetzner" <<<'systemctl reboot' || true
    sleep 30
    for i in $(seq 1 30); do ssh "${ssh_opts[@]}" "$hetzner" true 2>/dev/null && break; sleep 10; done
    sleep 30
    after=$(rsh "$hetzner" <<<'systemctl list-units --type=service --state=running --no-legend | awk "{print \$1}" | grep -E "^zyn|^zynscan" | sort')
    missing=$(comm -23 <(echo "$before") <(echo "$after"))
    [ -z "$missing" ] && echo "   every zyn unit is back" || { echo "   NOT BACK:"; echo "$missing" | sed 's/^/     /'; }
    rsh "$hetzner" <<<'uname -r; for p in 8111 8112 2222; do ss -tlnH | grep -q "127.0.0.1:$p " && echo "   tunnel :$p up" || echo "   tunnel :$p not up yet"; done'
  fi
else
  echo "   no reboot pending"
fi

echo "== Your admin key (~/.ssh/id_ed25519: root on both servers, admin on Windows)"
if ssh-keygen -y -P '' -f ~/.ssh/id_ed25519 >/dev/null 2>&1; then
  if grep -q 'zyn-mac-tunnel<' ~/Library/LaunchAgents/dev.zyn.*.plist 2>/dev/null &&
     ask "put a passphrase on it now (you type it; the macOS keychain then holds it)"; then
    ssh-keygen -p -f ~/.ssh/id_ed25519
    grep -q '^ *UseKeychain yes' ~/.ssh/config 2>/dev/null || printf '\nHost *\n  UseKeychain yes\n  AddKeysToAgent yes\n' >> ~/.ssh/config
    ssh-add --apple-use-keychain ~/.ssh/id_ed25519
  else
    echo "   still without a passphrase (the tunnels must move to zyn-mac-tunnel first, step 3)"
  fi
else
  echo "   it has a passphrase"
fi

cat <<EOF

== Left for you
- The Air (share 02) was not reachable from here. On it: a passphrase on any
  admin key, chmod 600 /etc/zyn/*, and its tunnels started with ssh -N.
- Backups of everything rewritten end in .bak-$stamp.
EOF
