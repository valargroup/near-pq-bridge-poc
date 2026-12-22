#!/usr/bin/env bash
# Puts the released Zakura node and NEAR's sandbox node into bin/.
set -euo pipefail
cd "$(dirname "$0")/.."
ZAKURA=1.10.3
NEAR=2.15.3
mkdir -p bin work/dl

# fetch URL SHA256 FILE
fetch() {
  curl -fsSL --retry 3 --max-time 600 -o "work/dl/$3" "$1"
  echo "$2  work/dl/$3" | shasum -a 256 -c -
  tar -xzf "work/dl/$3" -C work/dl
}

near="https://s3-us-west-1.amazonaws.com/build.nearprotocol.com/nearcore"
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)
    fetch "$near/Linux-x86_64/$NEAR/near-sandbox.tar.gz" \
      861020039890f680f2123fa508152d22f6872925594bc4063d1df520f007ff80 near-sandbox.tar.gz
    install -m 755 work/dl/Linux-x86_64/near-sandbox bin/near-sandbox
    fetch "https://github.com/zakura-core/zakura/releases/download/v$ZAKURA/zakurad-v$ZAKURA-linux-x86_64.tar.gz" \
      b7a341c8296bc335e1f933bfd09d836e418028918519bdd9a0d4b531918564e9 zakurad.tar.gz
    install -m 755 "$(find work/dl -type f -name zakurad | head -1)" bin/zakurad
    ;;
  Darwin-arm64)
    fetch "$near/Darwin-arm64/$NEAR/near-sandbox.tar.gz" \
      ae6812e18e0fd6b816e2af6bb3d756470d674d5c9524e60033ab4478d379fba7 near-sandbox.tar.gz
    install -m 755 work/dl/Darwin-arm64/near-sandbox bin/near-sandbox
    # Zakura has no macOS release, so build its tag.
    [ -d work/zakura ] || git clone --depth 1 --branch "v$ZAKURA" https://github.com/zakura-core/zakura work/zakura
    (cd work/zakura && cargo build --release --locked --bin zakurad)
    install -m 755 work/zakura/target/release/zakurad bin/zakurad
    ;;
  *) echo "no pinned nodes for this machine" >&2; exit 1 ;;
esac
bin/zakurad --version
