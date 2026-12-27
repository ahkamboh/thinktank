#!/usr/bin/env python3
"""Side by side: Node v1 against Rust v2 (MiniLM, and the new leaf model), on copies of one store.

  python3 -I sidebyside.py <repo-root> <base-db> <queries.json> [<more-queries.json> ...] --out <dir>

<base-db> must already hold both vector tables (memories_vec and memories_vec2), so all three
editions search the same rows. It is copied three times into <dir>; the copies are what the
editions use and change. The live database is refused.

Measured, per edition:
  startup        spawn to `initialize` reply, 100 runs
  cold           spawn to the first memory_search reply with nothing running, 10 runs
                 (Rust: includes starting the daemon and loading the model)
  resume/search/save  100 calls each on one warm session, interleaved with the other
                 editions in 10 rounds so the machine's load falls on all of them alike
  ram            one session just started, the same session idle after work, and the peak
                 of 10 sessions searching at once (Node: 10 processes; Rust: 10 relays + daemon)
  cpu            % of one core while 10 sessions search, CPU ms per search, and % while idle
  disk           bytes of the tables each edition keeps
  install        program and model sizes
Load averages are recorded at every phase.
"""
import json
import os
import random
import shutil
import sqlite3
import statistics
import subprocess
import sys
import threading
import time

args = sys.argv[1:]
OUTDIR = args[args.index("--out") + 1]
pos = [a for i, a in enumerate(args) if a != "--out" and (i == 0 or args[i - 1] != "--out")]
REPO, BASE, QFILES = pos[0], pos[1], pos[2:]
HERE = os.path.dirname(os.path.abspath(__file__))
RUST = os.environ.get("THINKTANK_BIN") or os.path.realpath(os.path.join(HERE, "..", "bin", "thinktank"))
# BENCH_OLD_BIN adds old-minilm and old-leaf: another v2 build in the same run,
# so a before/after comparison sees the same machine load.
OLD = os.environ.get("BENCH_OLD_BIN")
NODE = "/opt/homebrew/bin/node"
NODE_CLI = os.path.join(REPO, "packages/cli/dist/cli.js")
LIVE = os.path.realpath(os.path.expanduser("~/.thinktank/thinktank.db"))
assert os.path.realpath(BASE) != LIVE, "never the live database"

QUERIES = []
for f in QFILES:
    for q in json.load(open(f)):
        if q["q"] not in [x["q"] for x in QUERIES]:
            QUERIES.append({"q": q["q"], "project": q.get("project")})
N = int(os.environ.get("BENCH_N", "100"))  # smaller only for a smoke test
SESSIONS = int(os.environ.get("BENCH_SESSIONS", "10"))
# BENCH_EDITIONS=rust-minilm,rust-leaf skips Node (100 Node sessions need about 40 GB).
EDITIONS = os.environ.get("BENCH_EDITIONS", "node,rust-minilm,rust-leaf").split(",")
# BENCH_LOAD=10,50,100 runs the concurrent phase at each size.
LOADS = [int(x) for x in os.environ.get("BENCH_LOAD", str(SESSIONS)).split(",") if x.strip()]
IDLE_S = float(os.environ.get("BENCH_IDLE_S", "30"))
assert len(QUERIES) >= N, f"need {N} distinct queries, have {len(QUERIES)}"
QUERIES = QUERIES[:N]


def load():
    return [round(x, 1) for x in os.getloadavg()]


def pct(xs, p):
    xs = sorted(xs)
    return round(xs[min(len(xs) - 1, int(round((len(xs) - 1) * p)))], 2)


def summary(xs):
    return {"n": len(xs), "p50": pct(xs, 0.5), "p95": pct(xs, 0.95), "mean": round(statistics.mean(xs), 2)}


def ps(pids, field):
    pids = [p for p in pids if p]
    if not pids:
        return {}
    out = subprocess.run(["ps", "-o", f"pid=,{field}=", "-p", ",".join(map(str, pids))], capture_output=True, text=True).stdout
    res = {}
    for line in out.strip().splitlines():
        pid, val = line.split(None, 1)
        res[int(pid)] = val.strip()
    return res


def rss_mb(pids):
    return round(sum(int(v) for v in ps(pids, "rss").values()) / 1024, 1)


def cpu_s(pids):
    total = 0.0
    for v in ps(pids, "time").values():  # [[dd-]hh:]mm:ss.cc
        parts = v.replace("-", ":").split(":")
        secs = 0.0
        for p in parts:
            secs = secs * 60 + float(p)
        total += secs
    return total


class Edition:
    def __init__(self, name, cmd, db, extra):
        self.name, self.cmd, self.db, self.extra = name, cmd, db, extra
        self.rust = cmd[0] in (RUST, OLD)
        self.bin = cmd[0]

    def env(self):
        env = {k: v for k, v in os.environ.items() if k in ("HOME", "PATH", "TMPDIR")}
        env["THINKTANK_DB"] = self.db
        env["THINKTANK_IDLE_EXIT_SECS"] = "120"
        env.update(self.extra)
        return env

    def daemon_pid(self):
        if not self.rust:
            return None
        r = subprocess.run([self.bin, "status"], env=self.env(), capture_output=True, text=True)
        try:
            return json.loads(r.stdout).get("pid")
        except ValueError:
            return None

    def stop_daemon(self):
        if self.rust:
            subprocess.run([self.bin, "stop"], env=self.env(), capture_output=True)
            for _ in range(50):
                if self.daemon_pid() is None:
                    return
                time.sleep(0.1)


class Session:
    def __init__(self, ed):
        self.ed = ed
        t0 = time.perf_counter()
        self.p = subprocess.Popen(ed.cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=ed.env(), text=True)
        self.n = 0
        self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "sidebyside", "version": "1"}})
        self.startup_ms = (time.perf_counter() - t0) * 1000
        self.t0 = t0
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        self.p.stdin.flush()

    def rpc(self, method, params):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params}) + "\n")
        self.p.stdin.flush()
        return json.loads(self.p.stdout.readline())

    def call(self, tool, a):
        t0 = time.perf_counter()
        r = self.rpc("tools/call", {"name": tool, "arguments": a})
        ms = (time.perf_counter() - t0) * 1000
        assert "result" in r and not r["result"].get("isError"), (self.ed.name, tool, r)
        return ms

    def close(self):
        try:
            self.p.stdin.close()
            self.p.wait(timeout=15)
        except subprocess.TimeoutExpired:
            self.p.terminate()  # our own child, by its handle
            self.p.wait(timeout=15)


def sargs(q):
    return {"query": q["q"], "project": q["project"]} if q.get("project") else {"query": q["q"]}


WORDS = (["cache", "queue", "webhook", "retry policy", "rate limit", "build step", "log format", "backup job", "index", "timeout"],
         ["billing", "search", "auth", "uploads", "reports", "mailer", "sync", "exports", "alerts", "sessions"],
         ["Redis", "SQLite", "a cron job", "the worker pool", "S3", "a feature flag", "JSON lines", "exponential backoff", "two replicas", "a 30 s limit"],
         ["it halves p95", "the old one lost writes", "the vendor asked", "it is cheaper", "tests were flaky", "it fits the free tier", "on-call asked for it", "it keeps logs a week", "it is easier to debug", "the load doubled"])


def save_text(i):
    r = random.Random(i)
    a, b, c, d = (r.choice(w) for w in WORDS)
    return f"Bench note {i}: the {a} for {b} now uses {c}, because {d}. Owner: team {r.randint(1, 40)}."


def main():
    live_dir = os.path.dirname(LIVE) + os.sep
    assert not (os.path.realpath(OUTDIR) + os.sep).startswith(live_dir), "write the copies outside ~/.thinktank"
    os.makedirs(OUTDIR, exist_ok=True)
    eds = []
    for name, cmd, extra in (
        ("node", [NODE, "--no-warnings=ExperimentalWarning", NODE_CLI, "serve"], {}),
        ("rust-minilm", [RUST, "serve"], {"THINKTANK_EMBED": "minilm"}),
        ("rust-leaf", [RUST, "serve"], {"THINKTANK_EMBED": "leaf"}),
        ("old-minilm", [OLD or "", "serve"], {"THINKTANK_EMBED": "minilm"}),
        ("old-leaf", [OLD or "", "serve"], {"THINKTANK_EMBED": "leaf"}),
    ):
        if name not in EDITIONS:
            continue
        d = os.path.join(OUTDIR, name)
        if os.path.exists(d):
            shutil.rmtree(d)
        os.makedirs(d)
        db = os.path.join(d, "thinktank.db")
        src, dst = sqlite3.connect(f"file:{BASE}?mode=ro", uri=True), sqlite3.connect(db)
        src.backup(dst)
        dst.close(), src.close()
        eds.append(Edition(name, cmd, db, extra))
    for ed in eds:
        ed.stop_daemon()

    res = {"machine": {"cpu": subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True).stdout.strip(),
                       "cores": os.cpu_count(), "ram_gb": int(subprocess.run(["sysctl", "-n", "hw.memsize"], capture_output=True, text=True).stdout) // 2**30},
           "memories": sqlite3.connect(f"file:{BASE}?mode=ro", uri=True).execute("select count(*) from memories").fetchone()[0],
           "load": {"start": load()}, "editions": {e.name: {} for e in eds}}
    R = res["editions"]

    # Startup: 100 spawns each, interleaved. Rust relays find their daemon already running.
    warm = {e.name: Session(e) for e in eds if e.rust}
    for s in warm.values():
        s.call("memory_stats", {})
    st = {e.name: [] for e in eds}
    for i in range(N):
        for e in eds:
            s = Session(e)
            st[e.name].append(s.startup_ms)
            s.close()
    for s in warm.values():
        s.close()
    for e in eds:
        R[e.name]["startup_ms"] = summary(st[e.name])
    res["load"]["startup"] = load()

    # Cold: nothing running, spawn to the first search reply.
    cold = {e.name: [] for e in eds}
    for i in range(min(10, N)):
        for e in eds:
            e.stop_daemon()
            s = Session(e)
            s.call("memory_search", sargs(QUERIES[i]))
            cold[e.name].append((time.perf_counter() - s.t0) * 1000)
            s.close()
    for e in eds:
        R[e.name]["cold_first_search_ms"] = summary(cold[e.name])
        e.stop_daemon()
    res["load"]["cold"] = load()

    # One warm session each. RAM just started, then 100 resume, search and save in 10 rounds.
    sess = {}
    for e in eds:
        s = Session(e)
        time.sleep(2.0)  # the Rust relay starts and warms its daemon after `initialized`
        R[e.name]["ram_mb_just_started"] = rss_mb([s.p.pid, e.daemon_pid()])
        sess[e.name] = s
    projects = [r[0] for r in sqlite3.connect(f"file:{BASE}?mode=ro", uri=True).execute(
        "select project from memories where status='active' and project is not null group by project order by count(*) desc limit 25")]
    lat = {e.name: {"memory_resume": [], "memory_search": [], "memory_save": []} for e in eds}
    round_load = []
    rounds = max(1, N // 10)
    for rnd in range(rounds):
        order = eds[rnd % 3:] + eds[:rnd % 3]
        for e in order:
            s = sess[e.name]
            for j in range(N // rounds):
                k = rnd * (N // rounds) + j
                lat[e.name]["memory_resume"].append(s.call("memory_resume", {"project": projects[k % len(projects)]}))
                lat[e.name]["memory_search"].append(s.call("memory_search", sargs(QUERIES[k])))
                lat[e.name]["memory_save"].append(s.call("memory_save", {"text": save_text(k), "project": "bench-sidebyside", "tool": "bench", "source": "bench"}))
        round_load.append(load()[0])
    for e in eds:
        for tool, xs in lat[e.name].items():
            R[e.name][tool + "_ms"] = summary(xs)
    res["load"]["latency_rounds_1min"] = round_load

    # Idle: all three sessions open, no calls, for IDLE_S seconds (30).
    pids = {e.name: [sess[e.name].p.pid, e.daemon_pid()] for e in eds}
    c0 = {n: cpu_s(p) for n, p in pids.items()}
    time.sleep(IDLE_S)
    for e in eds:
        R[e.name]["cpu_pct_idle"] = round((cpu_s(pids[e.name]) - c0[e.name]) / IDLE_S * 100, 2)
        R[e.name]["ram_mb_idle_after_work"] = rss_mb(pids[e.name])
    res["load"]["idle"] = load()
    for s in sess.values():
        s.close()

    # Load: n sessions at once (each size in LOADS), 20 searches each, one edition at a time.
    for e, n_sessions in [(e, n) for e in eds for n in LOADS]:
        ss = [Session(e) for _ in range(n_sessions)]
        for s in ss:
            s.call("memory_search", sargs(QUERIES[0]))
        allp = [s.p.pid for s in ss] + [e.daemon_pid()]
        peak = [rss_mb(allp)]
        stop = threading.Event()

        def sample():
            while not stop.is_set():
                peak.append(rss_mb(allp))
                time.sleep(0.1)

        th = threading.Thread(target=sample)
        th.start()
        lats, lock = [], threading.Lock()

        def work(i, s):
            mine = [s.call("memory_search", sargs(QUERIES[(i * 10 + j) % N])) for j in range(20)]
            with lock:
                lats.extend(mine)

        c0 = cpu_s(allp)
        t0 = time.perf_counter()
        ts = [threading.Thread(target=work, args=(i, s)) for i, s in enumerate(ss)]
        for t in ts:
            t.start()
        for t in ts:
            t.join()
        wall = time.perf_counter() - t0
        used = cpu_s(allp) - c0
        stop.set()
        th.join()
        row = {"sessions": n_sessions,
            "search_ms": summary(lats), "searches_per_s": round(len(lats) / wall, 1),
            "ram_mb_peak": max(peak), "ram_mb_end": rss_mb(allp),
            "daemon_rss_mb_end": rss_mb([p for p in [e.daemon_pid()] if p]) if e.rust else None,
            "cpu_pct_busy": round(used / wall * 100, 1), "cpu_ms_per_search": round(used * 1000 / len(lats), 1),
            "load_1min": load()[0],
        }
        R[e.name].setdefault("load_by_sessions", {})[str(n_sessions)] = row
        if n_sessions == LOADS[0]:
            R[e.name]["load_sessions"] = row
        for s in ss:
            s.close()
        e.stop_daemon()

    # Disk: bytes per table group in one copy (all copies hold the same tables).
    con = sqlite3.connect(f"file:{eds[0].db}?mode=ro", uri=True)
    sizes = dict(con.execute("select name, sum(pgsize) from dbstat group by name").fetchall())
    con.close()
    v1 = sum(b for n, b in sizes.items() if not n.startswith("memories_vec2") and (n.startswith("memories") or n in ("contradictions", "sqlite_sequence", "sqlite_schema", "sqlite_master")))
    vec2 = sum(b for n, b in sizes.items() if n.startswith("memories_vec2"))
    v2_extra = sum(sizes.values()) - v1 - vec2
    res["disk_mb"] = {"v1_tables": round(v1 / 2**20, 1), "v2_extra_tables": round(v2_extra / 2**20, 1), "leaf_vectors": round(vec2 / 2**20, 1)}

    def du_mb(p):
        out = subprocess.run(["du", "-sk", p], capture_output=True, text=True).stdout.split()
        return round(int(out[0]) / 1024, 1) if out else None

    node_real = os.path.realpath(NODE)
    models = os.path.expanduser("~/.thinktank/models")
    leaf = os.path.join(models, "MongoDB/mdbr-leaf-ir")
    leaf_needed = ["model.safetensors", "2_Dense/model.safetensors", "tokenizer.json", "config.json", "tokenizer_config.json",
                   "config_sentence_transformers.json", "1_Pooling/config.json", "2_Dense/config.json"]
    # Homebrew's node is a small launcher around lib/libnode.*.dylib: count both.
    node_lib = os.path.join(os.path.dirname(os.path.dirname(node_real)), "lib")
    libnode = sum(os.path.getsize(os.path.join(node_lib, f)) for f in os.listdir(node_lib) if f.startswith("libnode")) if os.path.isdir(node_lib) else 0
    res["install_mb"] = {
        "node_runtime": round((os.path.getsize(node_real) + libnode) / 2**20, 1),
        "node_modules": du_mb(os.path.join(REPO, "node_modules")),
        "rust_binary": round(os.path.getsize(RUST) / 2**20, 1),
        "model_minilm": du_mb(os.path.join(models, "Xenova/all-MiniLM-L6-v2")),
        "model_leaf": round(sum(os.path.getsize(os.path.join(leaf, f)) for f in leaf_needed) / 2**20, 1),
    }
    res["load"]["end"] = load()
    out = os.path.join(OUTDIR, "sidebyside.json")
    json.dump(res, open(out, "w"), indent=1)
    print(json.dumps(res, indent=1))


main()
