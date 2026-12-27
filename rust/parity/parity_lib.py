"""Shared helpers for the parity scripts (MCP clients, DB copies)."""
import json
import os
import random
import re
import shutil
import sqlite3
import subprocess
import sys
import time

REPO, BACKUP, WORK = sys.argv[1], sys.argv[2], sys.argv[3]
LEAF = "--leaf" in sys.argv
NODE = "/opt/homebrew/bin/node"
NODE_CLI = os.path.join(REPO, "packages/cli/dist/cli.js")
HERE = os.path.dirname(os.path.abspath(__file__))
RUST = os.environ.get("THINKTANK_BIN") or os.path.join(HERE, "..", "bin", "thinktank")
LIVE = os.path.expanduser("~/.thinktank/thinktank.db")

assert not (os.path.realpath(WORK) + os.sep).startswith(os.path.dirname(os.path.realpath(LIVE)) + os.sep), "keep the work dir outside ~/.thinktank"
assert os.path.realpath(BACKUP) != os.path.realpath(LIVE), "never the live database"
os.makedirs(WORK, exist_ok=True)


def copy_db(name):
    d = os.path.join(WORK, name)
    if os.path.exists(d):
        shutil.rmtree(d)
    os.makedirs(d)
    dst = os.path.join(d, "thinktank.db")
    src = sqlite3.connect(BACKUP)
    out = sqlite3.connect(dst)
    src.backup(out)
    out.close()
    src.close()
    return dst


class Mcp:
    def __init__(self, cmd, db, extra_env=None):
        env = {k: v for k, v in os.environ.items() if k in ("HOME", "PATH", "TMPDIR")}
        env["THINKTANK_DB"] = db
        env.update(extra_env or {})
        self.p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env, text=True)
        self.n = 0
        self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "parity", "version": "1"}})
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        self.p.stdin.flush()

    def rpc(self, method, params):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params}) + "\n")
        self.p.stdin.flush()
        return json.loads(self.p.stdout.readline())

    def call(self, tool, args):
        r = self.rpc("tools/call", {"name": tool, "arguments": args})["result"]
        return r["content"][0]["text"], bool(r.get("isError"))

    def close(self):
        self.p.stdin.close()
        try:
            self.p.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.p.terminate()  # our own child, by its handle
            self.p.wait(timeout=10)


def node_server(db):
    return Mcp([NODE, "--no-warnings=ExperimentalWarning", NODE_CLI, "serve"], db)


def rust_server(db, space="minilm"):
    return Mcp([RUST, "serve"], db, {"THINKTANK_EMBED": space, "THINKTANK_IDLE_EXIT_SECS": "30"})


def rust_stop(db):
    env = {k: v for k, v in os.environ.items() if k in ("HOME", "PATH", "TMPDIR")}
    env["THINKTANK_DB"] = db
    subprocess.run([RUST, "stop"], env=env, capture_output=True)


