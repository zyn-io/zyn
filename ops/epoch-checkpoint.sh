#!/usr/bin/env bash
# Print a recent epoch checkpoint for Nap and the SDK to ship (WAL-8).
#
#   ops/epoch-checkpoint.sh <node rpc url> <chain id>
#
# Nap and the SDK refuse to sign over an epoch later than a shipped
# checkpoint plus the time since (at the node's seal floor, one epoch a
# second at most, and at most a day beyond the nominal rate). An old
# checkpoint only loosens that, so refresh it at each Nap release. Paste the
# lines into apps/nap-web/src/core.js and packages/zyn-sdk/src/checkpoints.ts
# EPOCH_CHECKPOINTS. Run it only against a node or ZynScan you run, and check
# its replay agrees.
set -euo pipefail
rpc="${1:?usage: epoch-checkpoint.sh <node rpc url> <chain id>}"
chain="${2:?usage: epoch-checkpoint.sh <node rpc url> <chain id>}"
curl -fsS --max-time 20 -H 'content-type: text/plain' \
  --data '{"jsonrpc":"2.0","id":1,"method":"zyn_status"}' "$rpc" |
  python3 -c '
import json, sys, time
chain = int(sys.argv[1])
r = json.load(sys.stdin)["result"]
if r.get("chain") != chain:
    sys.exit("that node is on chain %s, not %s" % (r.get("chain"), chain))
e = int(r["epoch"])
# A few epochs of headroom: the checkpoint must not be below the chain at `at`.
at = int(time.time() * 1000)
print(f"Nap (core.js):        {chain}: Object.freeze({{ epoch: \x27{e + 60}\x27, at: {at} }}),")
print(f"SDK (checkpoints.ts): {chain}: Object.freeze({{ epoch: \x27{e + 60}\x27, atMs: {at} }}),")
' "$chain"
