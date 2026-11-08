#!/usr/bin/env bash
# Refresh an offline-payment witness's snapshot roots (zyn-witness serve,
# ZYN_WITNESS_ROOTS) from a node's zyn_witnessRoots. Run it on the witness
# device whenever it is online, e.g. from cron every 30 minutes. The witness
# re-reads the file on every request, so no restart is needed.
#
#   ops/witness-roots.sh <node rpc url> <roots file>
#
# The file is replaced atomically and only with a well-formed answer, so a
# failed fetch leaves the witness with the roots it last had.
set -euo pipefail

rpc="${1:?usage: witness-roots.sh <node rpc url> <roots file>}"
out="${2:?usage: witness-roots.sh <node rpc url> <roots file>}"
tmp="$(mktemp "${out}.XXXXXX")"
trap 'rm -f "$tmp"' EXIT

curl -fsS --max-time 20 -H 'content-type: text/plain' \
  --data '{"jsonrpc":"2.0","id":1,"method":"zyn_witnessRoots"}' "$rpc" |
  python3 -c '
import json, re, sys, time
r = json.load(sys.stdin)["result"]
if not r.get("active"):
    sys.exit("offline payments are not active on this chain")
rows = [(int(x["epoch"]), x["root"]) for x in r["roots"]]
if not rows or not all(re.fullmatch("[0-9a-f]{64}", h) for _, h in rows):
    sys.exit("no well-formed roots in the answer")
if not isinstance(r.get("epoch"), int) or r["epoch"] < 0:
    sys.exit("no current epoch in the answer")
# The chain'"'"'s epoch now, and this machine'"'"'s time: the witness counts
# from these, not from the newest root, which lags a snapshot.
print("now", r["epoch"], int(time.time()))
for e, h in rows:
    print(e, h)
' > "$tmp"

chmod 0644 "$tmp"
mv "$tmp" "$out"
trap - EXIT
echo "witness roots: $(wc -l < "$out") snapshot roots written to $out"
