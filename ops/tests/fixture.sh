# shellcheck shell=bash
# The hosts as the fake ssh answers for them (ops/tests/infra-rollout.test.sh).
# Scenario knobs, from the environment:
#   FAIL_UNIT     the apply of this unit fails on the host (and the host restores it)
#   WHO_BAD       an address answers --who as a share nobody upgraded
#   CONSTS_E      the activation constants the uploaded build reports (default: none set)
#   TIP_EPOCH     the node's epoch (default 5000)
#   FENCE_STATE   the node's fence field (default held)
#   SOL_SHARE     the mainnet custodians also hold a Solana share
#   NO_ATTEST_MIRRORS  the replicas' env files lack ZYN_REPLICA_ATTEST_MIRRORS

id_of() {
  case $1 in
    zyn-custodian) [ "${2%%@*}" = wsl:tobia ] && printf 'c3%.0s' $(seq 32) || printf 'a1%.0s' $(seq 32) ;;
    zyn-custodian-testnet) printf 'b2%.0s' $(seq 32) ;;
    zyn-custodian-main) [ "${2%%@*}" = wsl:tobia ] && printf 'e5%.0s' $(seq 32) || printf 'd4%.0s' $(seq 32) ;;
  esac
}
bin_of() {
  case $1 in
    zyn-object-node|zyn-object-mainnet) echo /usr/local/bin/zyn-object-node ;;
    zynscan|zynscan-mainnet) echo /usr/local/bin/zynscan ;;
    zyn-custodian*) echo /usr/local/bin/zyn-custodian ;;
    zyn-object-replica*) echo /usr/local/bin/zyn-object-replica ;;
    *) echo "/usr/local/bin/$1" ;;
  esac
}
# Whether a unit's env file holds ZYN_CUSTODY_LEDGER_INIT, as the host would have it:
# staged by env-stage, made real by a successful apply, removed by env-edit or a restore.
initf() { echo "$FAKE_DIR/init.$(printf '%s|%s' "$1" "$2" | tr '/:@|' '____')"; }
P="0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"

respond() {
  local where=$1 tag=$2 u
  shift 2
  case $tag in
    probe-unit)
      u=$1; shift
      echo "exists=yes"; echo "active=active"; echo "bin=$(bin_of "$u")"; echo "sha=0000old"; echo "user=root"
      echo "envfiles=/etc/zyn/$u.env"; echo "pid=4242"
      for v in "$@"; do
        case $v in
          ZYN_DATA_DIR) if [ -n "${HOSTILE_DATA:-}" ]; then echo "env.$v=$HOSTILE_DATA"; else echo "env.$v=/var/lib/zyn/$u"; fi ;;
          ZYN_EPOCH_SECS) echo "env.$v=10" ;;
          ZYN_CUSTODY_SHARE) echo "env.$v=/var/zyn/$u" ;;
          ZYN_CUSTODY_SOLANA_SHARE) [ -n "${SOL_SHARE:-}" ] && [ "$u" = zyn-custodian-main ] && echo "env.$v=/var/zyn/sol" || echo "env.$v=" ;;
          ZYN_REPLICA_DIR)
            case $u in zyn-object-replica) echo "env.$v=/var/lib/zyn/replica-212" ;; zyn-object-replica-main) echo "env.$v=/var/lib/zyn/replica-26460" ;; *) echo "env.$v=" ;; esac ;;
          \?*) [ -n "${NO_ATTEST_MIRRORS:-}" ] && echo "set.${v#\?}=no" || echo "set.${v#\?}=yes" ;;
          ZYN_CUSTODIANS)
            case $u in
              zyn-object-node) if [ -n "${HOSTILE_ADDR:-}" ]; then echo "env.$v=$HOSTILE_ADDR"; else echo "env.$v=127.0.0.1:8210,127.0.0.1:8311,127.0.0.1:8411"; fi ;;
              zyn-object-mainnet) echo "env.$v=127.0.0.1:8212,127.0.0.1:8211,127.0.0.1:8213" ;;
            esac ;;
          *) echo "env.$v=" ;;
        esac
      done ;;
    host-facts)
      if [ -n "${HOSTILE_NUM:-}" ]; then echo "now=$HOSTILE_NUM"; else echo "now=$(date +%s)"; fi
      for p in "$@"; do echo "free_kb.$p=99999999"; echo "used_kb.$p=1000"; done ;;
    seq-health)
      echo "epoch=${TIP_EPOCH:-5000}"; echo "seq=99"; echo "anchored_epoch=4990"; echo "term=0"; echo "fence=${FENCE_STATE:-held}"
      echo "anchor=4990:$P" ;;
    scan-agrees|replica-gate|mirror-gate|mirror-file|mkdir-owned) echo "OK $1" ;;
    custodian-files)
      echo "share=share-1.bin owner=root mode=600"; echo "viewing=present mode=600 chars=192"
      if [ -n "${LEDGER_PRESENT:-}" ]; then echo "ledger=present"; else echo "ledger=none"; fi; echo "treasury_ledger=none" ;;
    env-stage)
      local f=$1 st=$2 c
      shift 2
      for c in "$@"; do
        case $c in
          ZYN_CUSTODY_LEDGER_INIT=yes) touch "$(initf "$where" "$f").set" ;;
          -ZYN_CUSTODY_LEDGER_INIT) touch "$(initf "$where" "$f").unset" ;;
        esac
        case $c in -*) ;; *) echo "SET $c" ;; esac
      done
      echo "STAGED $f.new-$st" ;;
    keygen) echo "PUB $P" ;;
    custody-check)
      if [ "${3:-}" = --who ]; then
        case $where in
          *168.119.53.39)
            echo "127.0.0.1:8210 $(id_of zyn-custodian hetzner)"
            if [ -n "${WHO_BAD:-}" ]; then echo "127.0.0.1:8311 $(printf 'ff%.0s' $(seq 32))"; else echo "127.0.0.1:8311 $(id_of zyn-custodian-testnet contabo)"; fi
            echo "127.0.0.1:8411 $(id_of zyn-custodian wsl:tobia@x)" ;;
          *95.111.240.24)
            echo "127.0.0.1:8212 $(id_of zyn-custodian-main hetzner)"
            echo "127.0.0.1:8211 $(id_of zyn-custodian-main wsl:tobia@x)"
            echo "127.0.0.1:8213 NO-ANSWER unknown_op" ;;
        esac
      else
        echo "committed x"; echo "round one: 2 of 3 committed, threshold 2; round two was not sent, nothing was signed"
      fi ;;
    log-wait) echo "OK zynzapd: anchor for epoch 5001 (root $P) broadcast as tx from Orchard" ;;
    log-count) echo 0 ;;
    backup) echo "BACKUP /root/zyn-rollout-backup-$1.tgz 00" ;;
    apply-start) : ;;
    apply-poll)
      u=${1#/root/.zyn-rollout-apply-}
      u=${u%-*-*.sh}
      if [ "${FAIL_UNIT:-}" = "$u" ]; then
        printf 'RC 1\nMODE inplace\nBACKUP x\nFAILED %s stopped\nRESTORED %s runs its previous binary and env\n' "$u" "$u"
        return 0
      fi
      local k
      k=$(initf "$where" "/etc/zyn/$u.env")
      [ -e "$k.set" ] && touch "$k"
      [ -e "$k.unset" ] && rm -f "$k"
      rm -f "$k.set" "$k.unset"
      echo "RC 0"; echo "MODE inplace"; echo "BACKUP $(bin_of "$u").bak"
      case $u in
        zyn-custodian*) echo "GATE share zcash $(id_of "$u" "$where") serving on"; echo "GATE answering only chain 1 requests signed by coordinator $P" ;;
        zyn-object-node|zyn-object-mainnet) echo "GATE sealed epoch" ;;
      esac
      echo "OK $u" ;;
    restore-unit) rm -f "$(initf "$where" "/etc/zyn/$1.env")"; echo "RESTORED $1" ;;
    env-edit) for c in "$@"; do [ "$c" = -ZYN_CUSTODY_LEDGER_INIT ] && rm -f "$(initf "$where" "$1")"; done; echo "UNSET" ;;
    env-has) [ -e "$(initf "$where" "$1")" ] && echo has=yes || echo has=no ;;
    backup-env-check) [ -n "${NO_BACKUP_ENV:-}" ] && { echo "FAIL no $1"; return 1; }; echo "OK $1" ;;
    install-backup) echo "OK backup installed" ;;
    backup-run)
      if [ -n "${HOSTILE_NAME:-}" ]; then echo "SENT $HOSTILE_NAME"; else echo "SENT zyn-backup-$1-20261108T120000Z.zsl"; fi
      echo "OK timer zyn-backup@$1.timer" ;;
    consts)
      local e=${CONSTS_E:-18446744073709551615} m=18446744073709551615
      for k in HARDENING_FROM EXIT_RULES_FROM; do echo "MAINNET_$k=${CONSTS_MAIN_E:-$m}"; echo "TESTNET_$k=$e"; done
      echo "MAINNET_WITNESS_FROM=$m"; echo "TESTNET_WITNESS_FROM=$m"
      echo "MAINNET_TYPED_FROM=$m"; echo "TESTNET_TYPED_FROM=${CONSTS_T:-$m}"
      echo "MAINNET_OUTPUT_REFS_FROM=${CONSTS_MAIN_H:-$m}"; echo "TESTNET_OUTPUT_REFS_FROM=${CONSTS_H:-$m}" ;;
    zcash-facts) echo "zcash_tip=3600000"; echo "bridge_cursor=3599990" ;;
    run-scan) echo "chain 212: 99 records replayed from genesis"; echo "Verdict: clean." ;;
    cat-proposal) printf 'format=1\nchain=212\nverdict=clean\nproposed_epoch=40000\nassumed_epoch_secs=2\nTESTNET_HARDENING_FROM=40000\nTESTNET_EXIT_RULES_FROM=40000\nTESTNET_WITNESS_FROM=18446744073709551615\nTESTNET_OUTPUT_REFS_FROM=3611000\n' ;;
    *) : ;;
  esac
}
