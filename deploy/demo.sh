#!/usr/bin/env bash
# Runs the whole demo in the foreground, on loopback only: a Zcash node, a NEAR node, the
# signers and the coordinator. Every start is a fresh one: it deletes what the last run left.
# Usage: demo.sh DATA_DIR FIRST_PORT
# The coordinator listens on FIRST_PORT, and the rest on the 40 ports after it.
set -euo pipefail
data="$1"
port="$2"
here="$(cd "$(dirname "$0")" && pwd)"
bin="${BIN:-$here/../bin}"
export ZAKURAD="$bin/zakurad"
near_port=$((port + 5))

# Only a folder this script made is deleted.
if [ -e "$data" ] && [ ! -e "$data/.near-pq-demo" ]; then
  echo "$data exists and is not a data folder of this demo" >&2
  exit 1
fi
rm -rf "$data"
mkdir -p "$data/zcash" "$data/near"
touch "$data/.near-pq-demo"

pids=()
stop() {
  trap - EXIT INT TERM
  kill "${pids[@]}" 2>/dev/null || true
  wait || true
}
trap stop EXIT
trap 'exit 0' INT TERM

"$here/chain.sh" "$data/zcash" $((port + 1)) > "$data/zcash.log" 2>&1 &
pids+=($!)

"$bin/near-sandbox" --home "$data/near" init --fast --account-id test.near --chain-id demo > "$data/near.log" 2>&1
# Slightly slower blocks than the default, so that a busy machine keeps up, and a shorter
# wait for a transaction before the coordinator asks again.
jq --arg rpc "127.0.0.1:$near_port" --arg net "127.0.0.1:$((port + 6))" \
  '.rpc.addr = $rpc | .network.addr = $net
    | .consensus.min_block_production_delay = {secs: 0, nanos: 250000000}
    | .rpc.polling_config.polling_interval = {secs: 0, nanos: 50000000}
    | .rpc.polling_config.polling_timeout = {secs: 5, nanos: 0}' "$data/near/config.json" > "$data/near/config.new"
mv "$data/near/config.new" "$data/near/config.json"
"$bin/near-sandbox" --home "$data/near" run >> "$data/near.log" 2>&1 &
pids+=($!)

# Signers make keys on every core. On Linux they lower that work's priority themselves; elsewhere
# the whole signer gets it, or the NEAR node starves while it starts.
first=
[ "$(uname -s)" = Linux ] || first="nice -n 19"
signers=()
for n in $(seq 1 20); do
  signer_port=$((port + 10 + n))
  $first "$bin/signer" "$signer_port" "http://127.0.0.1:$near_port" "$data/turn" > "$data/signer-$n.log" 2>&1 &
  pids+=($!)
  signers+=("http://127.0.0.1:$signer_port")
done

jq -n --arg listen "127.0.0.1:$port" --arg zcash "http://127.0.0.1:$((port + 1))" \
  --arg data "$data" --arg near "http://127.0.0.1:$near_port" --arg contracts "$here/../res" \
  --argjson max "${MAX_SESSIONS:-20}" --argjson own "${MAX_SESSIONS_PER_VISITOR:-20}" \
  --argjson idle "${IDLE_MINUTES:-15}" '{
    listen: $listen, zcash_url: $zcash, zcash_cookie: ($data + "/zcash/.cookie"),
    near_url: $near, near_key: ($data + "/near/validator_key.json"), contracts: $contracts,
    max_sessions: $max, max_sessions_per_visitor: $own, idle_minutes: $idle,
    signers: $ARGS.positional
  }' --args "${signers[@]}" > "$data/coordinator.json"
"$bin/coordinator" "$data/coordinator.json" &
pids+=($!)

# If any part stops, stop the rest, so that whoever started this can start it again.
while sleep 2; do
  for pid in "${pids[@]}"; do
    if ! kill -0 "$pid" 2>/dev/null; then
      echo "a part of the demo stopped; see the logs in $data" >&2
      exit 1
    fi
  done
done
