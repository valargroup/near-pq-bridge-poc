#!/usr/bin/env bash
# Uploads this checkout and the built contracts to the server, then installs them there.
# Usage: push.sh root@HOST
set -euo pipefail
cd "$(dirname "$0")/.."
ls res/bridge.wasm res/nbtc.wasm res/light_client.wasm >/dev/null
ssh=(ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=5 -o ServerAliveCountMax=6)
rsync -az --delete --exclude target --exclude '/stack/target' -e "${ssh[*]}" \
  stack deploy scripts tests res "$1:/root/near-pq-demo/"
"${ssh[@]}" "$1" /root/near-pq-demo/deploy/install.sh
