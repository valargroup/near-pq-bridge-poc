#!/usr/bin/env python3
"""Rehearses the demo with many visitors at once, over several rounds.

Each visitor opens a bridge, deposits, withdraws with some signers offline, and on every other
bridge replaces a signer. It looks at its bridge as an open page does, checks the books after
each step and then leaves without a word, as someone who closes the page. The next round begins
at once, so it can only start by taking over the places of closed pages.

Usage: rehearse.py URL VISITORS ROUNDS
"""
import collections
import json
import random
import statistics
import sys
import threading
import time
import urllib.error
import urllib.request

URL, VISITORS, ROUNDS = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
ZEC = 100_000_000
PATIENCE = 1800

lock = threading.Lock()
times = collections.defaultdict(list)
waited = collections.Counter()


def request(path, body=None):
    data = None if body is None else json.dumps(body).encode()
    for attempt in range(3):
        try:
            call = urllib.request.Request(URL + path, data, {"User-Agent": "rehearsal"})
            with urllib.request.urlopen(call, timeout=60) as reply:
                return json.load(reply)
        except urllib.error.HTTPError as error:
            return json.load(error)
        except (urllib.error.URLError, TimeoutError):
            # A read can be repeated. An action could then happen twice.
            if data is not None or attempt == 2:
                raise
            waited["reads repeated"] += 1
            time.sleep(1)


class Visitor:
    def __init__(self, number):
        self.number = number
        start = time.time()
        while "id" not in (reply := request("/api/sessions", {})):
            assert "in use" in reply["error"] or "already open" in reply["error"], reply
            assert time.time() - start < PATIENCE, "never got a place"
            with lock:
                waited["asked again for a place"] += 1
            time.sleep(5)
        self.path = f"/api/sessions/{reply['id']}"
        self.took("get a place", start)
        self.finish("start a bridge", time.time())

    def took(self, name, start):
        with lock:
            times[name].append(time.time() - start)

    def finish(self, name, start):
        while True:
            view = request(self.path)
            assert "error" not in view, f"{name}: {view}"
            if not view["busy"]:
                break
            assert time.time() - start < PATIENCE, f"{name} did not finish"
            time.sleep(1)
        operation = view["operations"][-1]
        assert operation["status"] == "done", f"{name}: {operation}"
        bridge = view["bridge"]
        assert bridge["held"] == bridge["issued"], f"{name}: the books do not match"
        self.took(name, start)
        return view

    def act(self, name, action, **body):
        time.sleep(random.uniform(0.5, 4))
        start = time.time()
        reply = request(f"{self.path}/{action}", body)
        assert "error" not in reply, f"{name}: {reply}"
        return self.finish(name, start)

    def visit(self):
        self.act("deposit", "deposit", person="alice", value=ZEC)
        offline = random.sample(range(16), 5)
        assert "error" not in request(f"{self.path}/power", {"operators": offline, "online": False})
        view = self.act("withdraw", "withdraw", person="alice", value=ZEC // 2)
        assert view["bridge"]["people"]["alice"]["tokens"] == ZEC // 2
        assert not set(view["operations"][-1]["signing"]["signed"]) & set(offline)
        assert "error" not in request(f"{self.path}/power", {"operators": offline, "online": True})
        if self.number % 2:
            self.act("replace a signer", "rotate", out=[random.randrange(16)])


def main():
    failures = []

    def one(number):
        try:
            Visitor(number).visit()
        except Exception as error:  # noqa: BLE001  (every failure is counted and shown)
            with lock:
                failures.append(f"visitor {number + 1}: {type(error).__name__}: {error}"[:400])

    for turn in range(ROUNDS):
        start, before = time.time(), len(failures)
        visitors = [threading.Thread(target=one, args=(n,)) for n in range(VISITORS)]
        for visitor in visitors:
            visitor.start()
            time.sleep(random.uniform(0, 1))
        for visitor in visitors:
            visitor.join()
        failed = len(failures) - before
        print(f"round {turn + 1}: {VISITORS - failed} of {VISITORS} visitors finished everything, "
              f"{time.time() - start:.0f} s", flush=True)
    for name, all_times in times.items():
        print(f"  {name}: {len(all_times)} times, typically {statistics.median(all_times):.1f} s, "
              f"at most {max(all_times):.1f} s")
    for name, count in waited.items():
        print(f"  {name}: {count} times")
    print(*failures, sep="\n", end="\n" if failures else "")
    print("FAIL" if failures else "PASS")
    sys.exit(bool(failures))


if __name__ == "__main__":
    main()
