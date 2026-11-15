#!/usr/bin/env bash
# Programs quickstart: build a devnet node on chain 7 (programs from
# genesis), start it on 127.0.0.1, run examples/programs.ts (open programs,
# deploy a vault, wrap and unwrap through it, read a view and its events,
# deploy a counter) and stop the node.
#
#   bash packages/zyn-sdk/scripts/programs-quickstart.sh
#
# Needs Rust (cargo) and Node 22.18 or newer. Nothing leaves this machine: the
# node listens on loopback with anchoring off, the token is made fresh for this
# run, and the example refuses any node that is not local.
#
#   ZYN_QS_PORT   port for the local node (default 8399)
#   CARGO_TARGET_DIR   where cargo builds (default: the repo's target/)
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../../.." && pwd)"
port="${ZYN_QS_PORT:-8399}"
target="${CARGO_TARGET_DIR:-$repo/target}"

command -v cargo >/dev/null || { echo "cargo is not installed" >&2; exit 1; }
command -v node >/dev/null || { echo "node is not installed" >&2; exit 1; }

echo "building zyn-object-node and zyn-devnet (first time takes a few minutes)"
(cd "$repo" && CARGO_TARGET_DIR="$target" cargo build -q -p zynzapd --bin zyn-object-node --bin zyn-devnet)

if (echo > "/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
  echo "something is already listening on 127.0.0.1:$port; set ZYN_QS_PORT to another port" >&2
  exit 1
fi

data="$(mktemp -d)"
token="$(node -e 'process.stdout.write(require("crypto").randomBytes(32).toString("hex"))')"
node_pid=""
cleanup() { [ -n "$node_pid" ] && kill "$node_pid" 2>/dev/null || true; rm -rf "$data"; }
trap cleanup EXIT

ZYN_CHAIN_ID=7 ZYN_LISTEN="127.0.0.1:$port" ZYN_DATA_DIR="$data" ZYN_EPOCH_SECS=3 ZYN_SUBMIT_TOKEN="$token" \
  "$target/debug/zyn-object-node" >"$data/node.log" 2>&1 &
node_pid=$!

for _ in $(seq 1 50); do
  curl -s -o /dev/null -d '{"jsonrpc":"2.0","id":1,"method":"zyn_status"}' "http://127.0.0.1:$port" && break
  kill -0 "$node_pid" 2>/dev/null || { echo "the node stopped:" >&2; cat "$data/node.log" >&2; exit 1; }
  sleep 0.2
done

echo "devnet node up on 127.0.0.1:$port (chain 7, 3-second epochs)"
ZYN_DEVNET_NODE="http://127.0.0.1:$port" ZYN_SUBMIT_TOKEN="$token" ZYN_DEVNET_BIN="$target/debug/zyn-devnet" \
  ZYN_PROGRAMS_DIR="$repo/objectvm/tests/programs" node "$here/../examples/programs.ts"
