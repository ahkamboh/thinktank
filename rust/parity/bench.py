#!/usr/bin/env python3
"""Benchmark the Rust and Node editions on a COPY of a thinktank database.

  python3 -I bench.py <repo-root> <db-copy> <queries.json> <out.json> [--node] [--space minilm|leaf]

Measures: binary size, client startup (spawn to initialize reply), cold
first search (no daemon running: includes starting it and loading the model),
warm search p50/p95 at 1, 10 and 100 concurrent clients, and resident memory
of the daemon and of each client. With --node, the Node edition at 1 and 10
clients for comparison (each Node process loads its own model).
"""
import json
import os
import statistics
import subprocess
import sys
import threading
import time

REPO, DB, QPATH, OUT = sys.argv[1:5]
WITH_NODE = "--node" in sys.argv
SPACE = sys.argv[sys.argv.index("--space") + 1] if "--space" in sys.argv else "minilm"
HERE = os.path.dirname(os.path.abspath(__file__))
RUST = os.environ.get("THINKTANK_BIN") or os.path.realpath(os.path.join(HERE, "..", "bin", "thinktank"))
NODE = "/opt/homebrew/bin/node"
NODE_CLI = os.path.join(REPO, "packages/cli/dist/cli.js")
QUERIES = [q["q"] for q in json.load(open(QPATH))]
assert os.path.realpath(DB) != os.path.realpath(os.path.expanduser("~/.thinktank/thinktank.db"))


def env_for():
    env = {k: v for k, v in os.environ.items() if k in ("HOME", "PATH", "TMPDIR")}
    env["THINKTANK_DB"] = DB
    env["THINKTANK_EMBED"] = SPACE
    env["THINKTANK_IDLE_EXIT_SECS"] = "60"
    return env


def rss_kb(pid):
    out = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    return int(out) if out else None


class Client:
    def __init__(self, cmd):
        t0 = time.perf_counter()
        self.p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env_for(), text=True)
        self.n = 0
        self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "bench", "version": "1"}})
        self.startup_ms = (time.perf_counter() - t0) * 1000
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        self.p.stdin.flush()

    def rpc(self, method, params):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params}) + "\n")
        self.p.stdin.flush()
        return json.loads(self.p.stdout.readline())

    def search(self, q):
        t0 = time.perf_counter()
        r = self.rpc("tools/call", {"name": "memory_search", "arguments": {"query": q}})
        assert not r["result"].get("isError"), r
        return (time.perf_counter() - t0) * 1000

    def close(self):
        self.p.stdin.close()
        try:
            self.p.wait(timeout=15)
        except subprocess.TimeoutExpired:
            self.p.terminate()  # our own child, by its handle
            self.p.wait(timeout=15)


def rust_cmd():
    return [RUST, "serve"]


def node_cmd():
    return [NODE, "--no-warnings=ExperimentalWarning", NODE_CLI, "serve"]


def pct(xs, p):
    xs = sorted(xs)
    return round(xs[min(len(xs) - 1, int(round((len(xs) - 1) * p)))], 2)


def daemon_status():
    r = subprocess.run([RUST, "status"], env=env_for(), capture_output=True, text=True)
    try:
        return json.loads(r.stdout)
    except ValueError:
        return {}


def stop_daemon():
    subprocess.run([RUST, "stop"], env=env_for(), capture_output=True)
    time.sleep(0.5)


def concurrent(cmd, n_clients, per_client, warm=True):
    clients = [Client(cmd) for _ in range(n_clients)]
    if warm:
        for c in clients:
            c.search(QUERIES[0])
    lat = []
    lock = threading.Lock()

    def work(i, c):
        mine = []
        for j in range(per_client):
            mine.append(c.search(QUERIES[(i * 7 + j) % len(QUERIES)]))
        with lock:
            lat.extend(mine)

    t0 = time.perf_counter()
    ts = [threading.Thread(target=work, args=(i, c)) for i, c in enumerate(clients)]
    for t in ts:
        t.start()
    for t in ts:
        t.join()
    wall = time.perf_counter() - t0
    client_rss = [rss_kb(c.p.pid) for c in clients]
    startup = [c.startup_ms for c in clients]
    st = daemon_status() if cmd == rust_cmd() else {}
    for c in clients:
        c.close()
    return {
        "clients": n_clients, "calls": len(lat), "p50_ms": pct(lat, 0.5), "p95_ms": pct(lat, 0.95),
        "throughput_per_s": round(len(lat) / wall, 1),
        "client_rss_mb_median": round(statistics.median([r for r in client_rss if r]) / 1024, 1),
        "client_rss_mb_total": round(sum(r for r in client_rss if r) / 1024, 1),
        "startup_ms_median": round(statistics.median(startup), 1),
        "daemon_rss_mb": round((st.get("rss_bytes") or 0) / 1048576, 1) if st else None,
    }


res = {"space": SPACE, "binary_bytes": os.path.getsize(RUST)}

# Cold: no daemon. One client starts it and loads the model.
stop_daemon()
c = Client(rust_cmd())
t0 = time.perf_counter()
cold = c.search(QUERIES[1])
res["rust_cold_first_search_ms"] = round(cold, 1)
st = daemon_status()
res["rust_daemon_rss_mb_after_first_search"] = round((st.get("rss_bytes") or 0) / 1048576, 1)
res["rust_client_rss_mb"] = round(rss_kb(c.p.pid) / 1024, 1)
warm = [c.search(q) for q in QUERIES]
res["rust_warm_1_client"] = {"p50_ms": pct(warm, 0.5), "p95_ms": pct(warm, 0.95)}
c.close()
res["rust_startup_ms"] = [round(Client(rust_cmd()).startup_ms, 1) for _ in range(1)]
res["rust"] = [concurrent(rust_cmd(), n, per) for n, per in ((1, 50), (10, 20), (100, 5))]
st = daemon_status()
res["rust_daemon_rss_mb_after_bench"] = round((st.get("rss_bytes") or 0) / 1048576, 1)
stop_daemon()

if WITH_NODE:
    c = Client(node_cmd())
    res["node_startup_ms"] = round(c.startup_ms, 1)
    res["node_rss_mb_idle"] = round(rss_kb(c.p.pid) / 1024, 1)
    res["node_cold_first_search_ms"] = round(c.search(QUERIES[1]), 1)
    res["node_rss_mb_after_model"] = round(rss_kb(c.p.pid) / 1024, 1)
    warm = [c.search(q) for q in QUERIES]
    res["node_warm_1_client"] = {"p50_ms": pct(warm, 0.5), "p95_ms": pct(warm, 0.95)}
    c.close()
    res["node"] = [concurrent(node_cmd(), n, per) for n, per in ((1, 50), (10, 20))]

json.dump(res, open(OUT, "w"), indent=1)
print(json.dumps(res, indent=1))
