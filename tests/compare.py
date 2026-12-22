#!/usr/bin/env python3
"""Measures separate against shared signatures for many coins on a running demo.

Usage: compare.py COINS [URL]. The server allows more than 10 coins only from its own machine.
"""
import json
import sys

count = int(sys.argv.pop(1))

import lifecycle  # noqa: E402  (reads the URL from what is left of the arguments)

lifecycle.started()
lifecycle.Bridge.limit = 1200
bridge = lifecycle.Bridge()
view, operation = bridge.run("compare", count=count)
gas = {
    kind: sum(tx["gas"] for tx in view["transactions"] if tx["title"] == title)
    for kind, title in {
        "separate": "Merge, signed separately",
        "together": "Merge, signed together",
    }.items()
}
for kind in ("separate", "together"):
    print(json.dumps({kind: operation[kind] | {"confirmation_gas": gas[kind]}}))
