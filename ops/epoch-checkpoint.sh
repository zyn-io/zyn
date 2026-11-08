#!/usr/bin/env bash
# Print a recent epoch checkpoint for Nap and the SDK to ship (WAL-8).
#
#   ops/epoch-checkpoint.sh <node rpc url> <chain id>
#
# Nap and the SDK refuse to sign over an epoch later than a shipped
# checkpoint plus the time since (at the node's seal floor, one epoch a
# second at most). The shipped default is epoch 0 on 1 Aug 2026, which is
# true but loose; a recent checkpoint from a node you run is tighter. Paste
# the line into apps/nap-web/src/core.js EPOCH_CHECKPOINTS and
# packages/zyn-sdk/src/checkpoints.ts. Run it only against your own node.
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
print(f"  {chain}: Object.freeze({{ epoch: \x27{e + 60}\x27, at: {int(time.time() * 1000)} }}),")
' "$chain"
