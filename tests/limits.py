#!/usr/bin/env python3
"""Checks the visitor limits and that idle sessions end.

Run it against a fresh demo started with small limits:
  MAX_SESSIONS=2 MAX_SESSIONS_PER_VISITOR=1 IDLE_MINUTES=1 deploy/demo.sh DATA_DIR FIRST_PORT
Usage: limits.py URL
"""
import json
import sys
import time
import urllib.error
import urllib.request

URL = sys.argv[1]


def request(path, body=None, visitor="local"):
    data = None if body is None else json.dumps(body).encode()
    headers = {"X-Forwarded-For": visitor}
    try:
        with urllib.request.urlopen(urllib.request.Request(URL + path, data, headers), timeout=60) as reply:
            return json.load(reply)
    except urllib.error.HTTPError as error:
        return json.load(error)


def refused(reply, why):
    assert why in reply.get("error", ""), reply


first = request("/api/sessions", {}, "192.0.2.1")["id"]
refused(request("/api/sessions", {}, "192.0.2.1"), "already open from your network")
second = request("/api/sessions", {}, "192.0.2.2")["id"]
refused(request("/api/sessions", {}, "192.0.2.3"), "every place in the demo is in use")
print("  limits: ok", flush=True)

while request(f"/api/sessions/{first}")["busy"]:
    time.sleep(0.5)
path = f"/api/sessions/{first}"
for action, body in {
    "deposit": {"person": "carol", "value": 100_000_000},
    "withdraw": {"person": "alice", "value": -1},
    "rotate": {"out": [0, 0]},
    "power": {"operators": [99], "online": False},
    "destroy": {},
}.items():
    request(f"/api/sessions/{second}")  # As its open page would, or it ends.
    reply = request(f"{path}/{action}", body, "192.0.2.1")
    if "error" not in reply:
        # Some requests can only be judged against the chain, so they fail after they start.
        while (view := request(path))["busy"]:
            time.sleep(0.5)
        assert view["operations"][-1]["status"] == "failed", action
assert "error" in request(f"{path}/compare", {"count": 11}, "192.0.2.1")
print("  bad requests: ok", flush=True)

# A session whose page was closed gives its place to its visitor's next one.
while request(f"/api/sessions/{second}")["busy"]:
    time.sleep(0.5)
refused(request("/api/sessions", {}, "192.0.2.2"), "already open from your network")
time.sleep(32)
assert "error" not in request(path), "a session in use ended"
newer = request("/api/sessions", {}, "192.0.2.2")["id"]
refused(request(f"/api/sessions/{second}"), "has ended")
second = newer
while request(f"/api/sessions/{second}")["busy"]:
    time.sleep(0.5)
refused(request("/api/sessions", {}, "192.0.2.3"), "every place in the demo is in use")
time.sleep(32)
assert "error" not in request(path), "a session in use ended"
newer = request("/api/sessions", {}, "192.0.2.3")["id"]
refused(request(f"/api/sessions/{second}"), "has ended")
second = newer
print("  a closed page gives its place to the next one: ok", flush=True)

# Only the first session is looked at, so only the second one ends.
start = time.time()
while time.time() - start < 150:
    assert "error" not in request(path), "a session in use ended"
    time.sleep(5)
refused(request(f"/api/sessions/{second}"), "has ended")
assert "id" in request("/api/sessions", {}, "192.0.2.4")
print("  idle session ended, and its place is free: ok")
