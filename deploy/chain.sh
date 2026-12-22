#!/usr/bin/env bash
# Runs the private Zcash chain in the foreground, on loopback only.
# Usage: chain.sh DATA_DIR RPC_PORT. It also uses the two ports after RPC_PORT.
# ZAKURAD is the node binary.
set -euo pipefail
data="$1"
rpc="$2"
here="$(cd "$(dirname "$0")" && pwd)"
mkdir -p "$data"
sed -e "s|@DATA@|$data|" -e "s|@RPC@|$rpc|" -e "s|@P2P@|$((rpc + 1))|" \
  -e "s|@ZAKURA_P2P@|$((rpc + 2))|" "$here/zakurad.toml" > "$data/zakurad.toml"
exec "${ZAKURAD:-$here/../work/zakura/target/release/zakurad}" -c "$data/zakurad.toml" start
