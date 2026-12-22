#!/usr/bin/env python3
"""Runs a bridge through its whole life on a running demo and checks the books each time.

Usage: lifecycle.py [URL]
"""
import json
import sys
import time
import urllib.error
import urllib.request

URL = sys.argv[1] if len(sys.argv) > 1 else "http://127.0.0.1:18800"
ZEC = 100_000_000


def request(path, body=None):
    data = None if body is None else json.dumps(body).encode()
    try:
        with urllib.request.urlopen(URL + path, data, timeout=60) as reply:
            return json.load(reply)
    except urllib.error.HTTPError as error:
        return json.load(error)


class Bridge:
    # Seconds one operation may take.
    limit = 240

    def __init__(self):
        reply = request("/api/sessions", {})
        assert "id" in reply, reply
        self.path = "/api/sessions/" + reply["id"]
        view = self.wait("create")
        assert view["operations"][0]["status"] == "done", view["operations"][0]

    def view(self):
        return request(self.path)

    def act(self, action, **body):
        return request(f"{self.path}/{action}", body)

    def until(self, name, ready, limit=None):
        start = time.time()
        while not ready(view := self.view()):
            assert time.time() - start < (limit or self.limit), f"{name} is stuck: {view['operations'][-1]}"
            time.sleep(0.2)
        print(f"  {name}: {time.time() - start:.1f} s", flush=True)
        return view

    def wait(self, name):
        view = self.until(name, lambda view: not view["busy"])
        self.check(view["bridge"])
        return view

    def check(self, bridge):
        """Every token is backed by a coin, and no coin is missing its tokens."""
        if not bridge:
            return
        assert bridge["held"] == bridge["issued"], bridge
        people = sum(person["tokens"] for person in bridge["people"].values())
        assert people + bridge["fees"] <= bridge["issued"], bridge

    def run(self, action, fails=None, **body):
        reply = self.act(action, **body)
        assert "error" not in reply, reply
        view = self.wait(action)
        operation = view["operations"][-1]
        if fails:
            assert operation["status"] == "failed" and fails in operation["error"], operation
        else:
            assert operation["status"] == "done", operation
        return view, operation

    def power(self, operators, online):
        reply = self.act("power", operators=operators, online=online)
        assert "error" not in reply, reply


def started():
    """Waits for a demo that is still starting."""
    deadline = time.time() + 90
    while True:
        try:
            status = request("/api/status")
            assert status["ok"], status
            return
        except urllib.error.URLError:
            assert time.time() < deadline, "the demo does not answer"
            time.sleep(0.5)


def tokens(view, person):
    return view["bridge"]["people"][person]["tokens"]


def main():
    started()
    bridge = Bridge()

    print("deposits")
    fund = bridge.view()["bridge"]["held"]
    assert fund == bridge.view()["bridge"]["fees"] == ZEC // 4
    view, _ = bridge.run("deposit", person="alice", value=2 * ZEC)
    assert tokens(view, "alice") == 2 * ZEC
    view, _ = bridge.run("deposit", person="bob", value=1 * ZEC)
    assert view["bridge"]["held"] == 3 * ZEC + fund
    assert all(coin["deposit"] for coin in view["bridge"]["coins"])

    print("gathering into the vault")
    view, _ = bridge.run("gather")
    [coin] = view["bridge"]["coins"]
    assert not coin["deposit"]
    bridge.run("gather", fails="already in the vault")

    print("a withdrawal with five signers offline")
    bridge.power([0, 1, 2, 3, 4], False)
    view, operation = bridge.run("withdraw", person="alice", value=1 * ZEC)
    assert tokens(view, "alice") == 1 * ZEC
    assert len(operation["signing"]["signed"]) == 11
    assert not set(operation["signing"]["signed"]) & {0, 1, 2, 3, 4}

    print("a withdrawal with six signers offline waits, and finishes when one returns")
    bridge.power([5], False)
    bridge.act("withdraw", person="bob", value=ZEC // 2)

    def stalled(view):
        signing = view["operations"][-1].get("signing")
        return signing and len(signing["signed"]) == 10 and signing["waiting"]

    bridge.until("ten signatures", stalled, 30)
    time.sleep(3)
    view = bridge.view()
    assert view["busy"] and stalled(view)
    assert "error" in bridge.act("gather"), "a second operation started"
    bridge.power([5], True)
    view = bridge.wait("the rest of the withdrawal")
    assert view["operations"][-1]["status"] == "done", view["operations"][-1]
    bridge.power([0, 1, 2, 3, 4], True)

    print("attacks")
    _, operation = bridge.run("withdraw", person="alice", value=ZEC // 4, first_try_ten=True)
    [refused] = [step["refused"] for step in operation["steps"] if "refused" in step]
    print("  the node on ten signatures:", refused)
    view, operation = bridge.run("steal")
    refusals = operation["steps"][-1]["refusals"]
    assert len(refusals) == 16
    assert {r["error"] for r in refusals} == {
        "the bridge contract has not approved this transaction"
    }

    print("rotation, and a late deposit to the old address")
    before = view["bridge"]["epochs"][-1]["vault_address"]
    bridge.run("deposit", person="alice", value=1 * ZEC)
    view, operation = bridge.run("rotate", out=[2, 7, 9])
    assert view["committee"] == [0, 1, 3, 4, 5, 6, 8, 10, 11, 12, 13, 14, 15, 16, 17, 18]
    assert view["bridge"]["epochs"][-1]["vault_address"] != before
    assert all(coin["epoch"] == 1 for coin in view["bridge"]["coins"])
    view, _ = bridge.run("deposit", person="bob", value=1 * ZEC, old_address=True)
    assert [c["epoch"] for c in view["bridge"]["coins"] if c["deposit"]] == [0]
    # The old committee still has its keys, so it can move the late coin.
    view, _ = bridge.run("gather")
    assert all(c["epoch"] == 1 and not c["deposit"] for c in view["bridge"]["coins"])
    view, _ = bridge.run("rotate", out=[16])
    assert 16 not in view["committee"] and 2 in view["committee"]
    bridge.run("withdraw", person="bob", value=ZEC // 2)

    print("separate and shared signatures")
    view, operation = bridge.run("compare", count=10)
    separate, together = operation["separate"], operation["together"]
    print("  separately:", separate)
    print("  together:  ", together)
    assert separate["signatures"] == 110 and together["signatures"] == 11
    assert separate["coins"] == together["coins"] == 10

    print("every transaction can be inspected")
    for tx in view["transactions"]:
        full = request(f"{bridge.path}/tx/{tx['txid']}")
        assert len(full["hex"]) == 2 * tx["bytes"]
        assert tx["near_tx"] and tx["block"]
        said = full["decoded"]
        spent = sum(coin["value"] for coin in said["inputs"])
        assert spent == sum(coin["value"] for coin in said["outputs"]) + said["fee"], said
        places = [coin["place"] for coin in said["inputs"] + said["outputs"]]
        assert "an address outside this demo" not in places, places
        if tx.get("signatures"):
            assert said["fee"] == tx["fee"] and len(said["inputs"]) == tx["inputs"]
            assert sum(len(coin.get("signers", [])) for coin in said["inputs"]) == tx["signatures"]
            assert None not in said["inputs"][0]["signers"]
    print("PASS")


if __name__ == "__main__":
    main()
