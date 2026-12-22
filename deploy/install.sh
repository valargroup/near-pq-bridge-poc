#!/usr/bin/env bash
# Installs or updates the demo on an Ubuntu 24.04 server. Run as root by push.sh, from the
# uploaded copy of this repository. Safe to run again.
set -euo pipefail
cd "$(dirname "$0")/.."
export DEBIAN_FRONTEND=noninteractive
need=()
for package in build-essential caddy curl jq pkg-config unattended-upgrades; do
  dpkg -s "$package" >/dev/null 2>&1 || need+=("$package")
done
if [ "${#need[@]}" -gt 0 ]; then
  # A new server may still be updating itself.
  cloud-init status --wait >/dev/null 2>&1 || true
  apt-get update -q
  apt-get -o DPkg::Lock::Timeout=300 install -yq "${need[@]}"
fi
if [ ! -x /root/.cargo/bin/cargo ]; then
  curl -fsSL --retry 3 https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
fi
export PATH="/root/.cargo/bin:$PATH"
nodes=
[ -x bin/near-sandbox ] && [ -x bin/zakurad ] || { scripts/nodes.sh & nodes=$!; }
(cd stack && cargo build --release --locked --bins)
[ -z "$nodes" ] || wait "$nodes"
install -m 755 stack/target/release/signer stack/target/release/coordinator bin/

id -u near-pq-demo >/dev/null 2>&1 ||
  useradd --system --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin near-pq-demo
systemctl stop near-pq-demo 2>/dev/null || true
install -d -m 755 /opt/near-pq-demo
for part in bin res deploy; do
  rm -rf "/opt/near-pq-demo/$part"
  cp -r "$part" "/opt/near-pq-demo/$part"
done
chown -R root:root /opt/near-pq-demo
chmod -R a+rX,go-w /opt/near-pq-demo
install -m 644 deploy/near-pq-demo{,-restart}.service deploy/near-pq-demo-restart.timer /etc/systemd/system/
install -m 644 deploy/Caddyfile /etc/caddy/Caddyfile
caddy validate --config /etc/caddy/Caddyfile --adapter caddyfile
systemctl daemon-reload
systemctl enable --now near-pq-demo near-pq-demo-restart.timer
systemctl reload-or-restart caddy
curl -fsS --retry 90 --retry-delay 2 --retry-all-errors http://127.0.0.1:18800/api/status
