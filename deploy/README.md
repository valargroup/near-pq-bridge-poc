# The demo server

`near-demo.valargroup.dev` runs the demo as one systemd service on a small Ubuntu server. Both
nodes and all the signers listen on loopback only, and Caddy passes requests to the coordinator.
The demo starts afresh every three days at 07:00 UTC, and whenever a part of it stops.

To install or update it on a server of your own, set its name in `Caddyfile`, build the contracts
with `scripts/contracts.sh`, and run:

```bash
deploy/push.sh root@HOST
```
