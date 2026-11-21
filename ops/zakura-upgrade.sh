#!/usr/bin/env bash
# Move Contabo's Zakura (container zakura-mainnet, nothing reads it) to a
# pinned release, keeping its state and settings — the same docker run as
# ops/zakura-bootstrap.remote.sh. Zakura upgrades its database in place on
# first start; older binaries then refuse it, so the old container is kept
# stopped as zakura-mainnet-<old> for reference, not for rollback.
#
#   ops/zakura-upgrade.sh 1.7.0
set -euo pipefail
tag=${1:?which Zakura release, e.g. 1.7.0}
ssh -o BatchMode=yes -o ConnectTimeout=10 root@95.111.240.24 bash -s -- "$tag" <<'REMOTE'
set -euo pipefail
tag=$1 name=zakura-mainnet
old=$(docker inspect -f '{{.Config.Image}}' "$name" | sed 's/.*://')
echo "== $name: zakura $old -> $tag"
[ "$old" = "$tag" ] && { echo "already on $tag"; exit 0; }
docker pull -q "zakuracore/zakura:$tag" >/dev/null
docker stop "$name" >/dev/null
docker update --restart=no "$name" >/dev/null
docker rename "$name" "$name-$old"
docker run -d --name "$name" --restart unless-stopped \
  -e ZAKURA_NETWORK__NETWORK=Mainnet \
  -e ZAKURA_NETWORK__LISTEN_ADDR=0.0.0.0:8233 \
  -e ZAKURA_STATE__CACHE_DIR=/var/cache/zakura \
  -e ZAKURA_RPC__COOKIE_DIR=/var/cache/zakura \
  -e ZAKURA_RPC__LISTEN_ADDR=0.0.0.0:8232 \
  -e ZAKURA_RPC__ENABLE_COOKIE_AUTH=false \
  -p 127.0.0.1:8242:8232 \
  -v /var/lib/zyn/zakura:/var/cache/zakura \
  "zakuracore/zakura:$tag" zakurad >/dev/null
echo "   started $name on $tag; old container kept stopped as $name-$old"
for _ in $(seq 1 30); do
  sleep 10
  h=$(curl -s -m5 -H 'content-type: application/json' \
      -d '{"jsonrpc":"2.0","id":1,"method":"getblockcount","params":[]}' 127.0.0.1:8242 |
      python3 -c 'import json,sys; print(json.load(sys.stdin)["result"])' 2>/dev/null || true)
  [ -n "$h" ] && { echo "   answering, height $h"; exit 0; }
done
echo "   not answering after 5 minutes (a database upgrade can take longer): docker logs --tail 20 $name"
REMOTE
