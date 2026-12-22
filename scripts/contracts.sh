#!/usr/bin/env bash
# Builds the three contracts into res/: our bridge, NEAR's token and NEAR's light client.
# Needs cargo-near and a clang that can target wasm32 (LLVM names its folder; Apple's cannot).
set -euo pipefail
cd "$(dirname "$0")/.."
root="$PWD"
llvm="${LLVM:-/opt/homebrew/opt/llvm/bin}"
export PATH="$llvm:$PATH" CC_wasm32_unknown_unknown="$llvm/clang" AR_wasm32_unknown_unknown="$llvm/llvm-ar"
mkdir -p res work

# The light client has no licence, so its source is fetched here and is not in this repository.
commit=ac30f6afd53e2f1f64158deff62832499ec123d6
[ -d work/light-client ] || git clone https://github.com/Near-One/btc-light-client-contract.git work/light-client
git -C work/light-client checkout -q "$commit"
(cd work/light-client && cargo near build non-reproducible-wasm --no-abi \
  --no-default-features --features zcash --manifest-path contract/Cargo.toml)
cp work/light-client/contract/target/near/btc_light_client_contract.wasm res/light_client.wasm

cd contracts
make nbtc
cp res/nbtc.wasm "$root/res/nbtc.wasm"
# The same flags as NEAR's own build. NEAR accepts at most 1,572,864 bytes.
cargo near build non-reproducible-wasm --no-default-features --features demo-chain --no-abi \
  --manifest-path contracts/satoshi-bridge/Cargo.toml --env RUSTC_BOOTSTRAP=1 \
  --env 'RUSTFLAGS=-C link-arg=-s -Zunstable-options -Cpanic=immediate-abort'
cp target/near/satoshi_bridge/satoshi_bridge.wasm "$root/res/bridge.wasm"
wc -c "$root"/res/*.wasm
