"""RM-131: the WiredTiger log (WAL) compressor -- none / zlib / snappy -- for secantusd-mdb.

One server, two load agents (`do-client`), the same workload under each of the
three log compressors, the arms rotated through every pass so drift in the
machine cannot favour one. `--target local` runs everything on this machine
(a smoke test of every arm, for seconds); `--target droplet` runs it on the
droplets `do-cluster` has up (`do-cluster up`, then `deploy --server-build
source --engine secantus`).

The arm is chosen with mongod's own `--wiredTigerJournalCompressor` (none,
snappy, zlib); the default of `secantusd-mdb` is snappy, as mongod's. No code
change is measured.

Every step is checked: a failing command, a server that does not listen, an
arm whose compressor is absent from the store's `WiredTiger.basecfg`, a run
with client errors or a missing result aborts the whole driver (exit non-zero)
rather than producing a row.

Usage:
    python bench/wal_compressor.py --target local --seconds 5 --passes 1 --out .scratch/smoke.json
    python bench/wal_compressor.py --target droplet --seconds 60 --passes 3 --out bench/results/mdb-droplet/<date>-wal-compressor/trials.json
"""

# ruff: noqa: E501

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
ARMS = ("none", "zlib", "snappy")

# (name, payload, doc_bytes, op_mix, writers in total across both clients)
CELLS = {
    "insert8k-random-8w": ("random", 8192, "insert=100", 8),
    "insert8k-random-16w": ("random", 8192, "insert=100", 16),
    "insert8k-repeat-16w": ("repeat", 8192, "insert=100", 16),
    "mix1k-random-16w": ("random", 1024, "insert=50,update=50", 16),
}

STATS_PY = r"""
import json, sys
from pymongo import MongoClient
c = MongoClient(sys.argv[1], serverSelectionTimeoutMS=5000)
log = c.admin.command("serverStatus")["wiredTiger"]["log"]
print(json.dumps({k: v for k, v in log.items() if isinstance(v, (int, float))}))
"""


class Host:
    """Run shell on this machine (`local`) or over ssh (`droplet`)."""

    def __init__(self, address: str | None, key: Path | None):
        self.address, self.key = address, key

    def sh(self, script: str, check: bool = True) -> str:
        if self.address is None:
            argv = ["bash", "-c", script]
        else:
            known = (
                Path(os.environ.get("SECANTUS_BENCH_STATE", REPO / "bench" / ".do-state"))
                / "known_hosts"
            )
            known.parent.mkdir(parents=True, exist_ok=True)
            argv = [
                "ssh", "-i", str(self.key), "-o", "StrictHostKeyChecking=accept-new",
                "-o", f"UserKnownHostsFile={known}", "-o", "ConnectTimeout=20",
                "-o", "BatchMode=yes", f"root@{self.address}", script,
            ]  # fmt: skip
        done = subprocess.run(argv, capture_output=True, text=True)
        if check and done.returncode != 0:
            raise SystemExit(
                f"ABORT: step failed on {self.address or 'local'} (exit {done.returncode})\n"
                f"--- script\n{script}\n--- stdout\n{done.stdout}\n--- stderr\n{done.stderr}"
            )
        return done.stdout


def value_for(index: int) -> float:
    sub = 64
    if index < sub:
        return float(index)
    octave = index // sub + 5
    shift = octave - 6
    return float((sub + index % sub) << shift) + (1 << shift) / 2


def percentile(counts: dict[int, int], total: int, p: float) -> float:
    seen, target = 0, p / 100 * total
    for idx in sorted(counts):
        seen += counts[idx]
        if seen >= target:
            return value_for(idx) / 1000
    return 0.0


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--target", choices=("local", "droplet"), required=True)
    ap.add_argument("--seconds", type=float, default=60)
    ap.add_argument("--passes", type=int, default=3)
    ap.add_argument("--cells", default=",".join(CELLS))
    ap.add_argument("--arms", default=",".join(ARMS))
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--server-bin", default=None)
    ap.add_argument("--client-bin", default=None)
    ap.add_argument("--python", default=None, help="python with pymongo, on the server")
    ap.add_argument("--key", type=Path, default=Path.home() / ".ssh" / "secantus-bench")
    a = ap.parse_args()

    if a.target == "local":
        root = REPO / ".scratch" / "walc"
        server = Host(None, None)
        clients = [server, server]
        port = 27018
        listen = f"127.0.0.1:{port}"
        bind = "127.0.0.1"
        server_bin = a.server_bin or str(REPO / "crates/secantusdb/target/debug/secantusd-mdb")
        client_bin = a.client_bin or str(REPO / "crates/target/debug/do-client")
        python = a.python or "/Users/jdrumgoole/GIT/SecantusDB/.venv/bin/python"
        work = str(root)
    else:
        sys.path.insert(0, str(REPO))
        import bench.do_pg_bench as d

        found = d._addresses()
        for role in ("server", "client-1", "client-2"):
            if role not in found:
                raise SystemExit(f"ABORT: no {role} droplet is up")
        server = Host(found["server"], a.key)
        clients = [Host(found["client-1"], a.key), Host(found["client-2"], a.key)]
        private = server.sh("hostname -I | tr ' ' '\\n' | grep '^10\\.' | tail -1").strip()
        if not re.fullmatch(r"10\.\d+\.\d+\.\d+", private):
            raise SystemExit(f"ABORT: no private address on the server ({private!r})")
        port = 27017
        listen = f"{private}:{port}"
        bind = "0.0.0.0"
        server_bin = a.server_bin or "/usr/local/bin/secantusd-mdb"
        client_bin = a.client_bin or "/opt/secantus-bench/do-client"
        python = a.python or "python3"
        work = "/root/walc"
    store, pidfile, slog = f"{work}/store", f"{work}/server.pid", f"{work}/server.log"
    server.sh(f"mkdir -p {work}")
    server.sh(f"test -x {server_bin}")
    for h in clients:
        h.sh(f"test -x {client_bin} && mkdir -p {work}")
    stats_py = f"{work}/stats.py"
    server.sh(f"cat > {stats_py} <<'PY'\n{STATS_PY}\nPY")
    if a.target == "droplet":
        server.sh(
            "python3 -c 'import pymongo' 2>/dev/null || (apt-get update -qq && apt-get install -y -qq python3-pymongo >/dev/null)"
        )
    server.sh(f"{python} -c 'import pymongo'")

    meta = {
        "server_version": server.sh(f"{server_bin} --version").strip(),
        "client_version": clients[0].sh(f"{client_bin} --version").strip(),
        "cpu": server.sh("lscpu 2>/dev/null | sed -n 's/^Model name: *//p' | head -1; nproc 2>/dev/null; sysctl -n hw.ncpu 2>/dev/null; true").strip(),
        "loadavg_start": server.sh("uptime").strip(),
        "disk_probe_cpu_then_fdatasync_per_s": server.sh(d._DISK_PROBE).strip().splitlines() if a.target == "droplet" else None,
        "git_head": subprocess.run(["git", "rev-parse", "HEAD"], cwd=REPO, capture_output=True, text=True).stdout.strip(),
        "seconds": a.seconds,
        "passes": a.passes,
    }  # fmt: skip
    print(json.dumps(meta, indent=1), flush=True)

    def stop_server() -> None:
        server.sh(
            f"if [ -f {pidfile} ]; then p=$(cat {pidfile}); kill $p 2>/dev/null || true; "
            f"for i in $(seq 600); do kill -0 $p 2>/dev/null || break; sleep 0.1; done; "
            f"if kill -0 $p 2>/dev/null; then echo 'server did not stop' >&2; exit 1; fi; rm -f {pidfile}; fi"
        )

    def start_server(arm: str) -> None:
        server.sh(
            f"nohup {server_bin} --host {bind} --port {port} --storage-path {store} --wiredTigerJournalCompressor {arm} "
            f">>{slog} 2>&1 </dev/null & echo $! > {pidfile}"
        )
        server.sh(
            f"p=$(cat {pidfile}); for i in $(seq 600); do kill -0 $p 2>/dev/null || {{ echo 'server died' >&2; tail -20 {slog} >&2; exit 1; }}; "
            f"(echo > /dev/tcp/127.0.0.1/{port}) 2>/dev/null && exit 0; sleep 0.1; done; echo 'not listening' >&2; exit 1"
        )

    def wt_log_stats() -> dict:
        return json.loads(server.sh(f"{python} {stats_py} mongodb://127.0.0.1:{port}"))

    rows = json.loads(a.out.read_text())["rows"] if a.out.exists() else []
    cells = a.cells.split(",")
    arms = a.arms.split(",")
    a.out.parent.mkdir(parents=True, exist_ok=True)
    try:
        with ThreadPoolExecutor(2) as pool:
            for p in range(a.passes):
                shift = p % len(arms)
                order = arms[shift:] + arms[:shift]
                for cell in cells:
                    payload, doc_bytes, mix, writers = CELLS[cell]
                    per_client = writers // 2
                    common = (
                        f"--addr {listen} --workers {per_client} --doc-bytes {doc_bytes} --preload 1000 "
                        f"--op-mix {mix} --payload {payload}"
                    )
                    for arm in order:
                        stop_server()
                        server.sh(f"rm -rf {store} {slog}; mkdir -p {store}")
                        start_server(arm)
                        # The arm must be in the store's own config, and ONLY the arm.
                        basecfg = server.sh(f"cat {store}/WiredTiger.basecfg")
                        m = re.search(r"log=\(([^)]*)\)", basecfg)
                        got = (
                            re.search(r"compressor=(\w+)", m.group(1)).group(1)
                            if m and "compressor=" in m.group(1)
                            else "none"
                        )
                        if got != arm:
                            raise SystemExit(
                                f"ABORT: arm {arm} but the store's log config says {got!r}: {basecfg[:400]}"
                            )
                        for k, h in enumerate(clients):
                            h.sh(f"{client_bin} setup {common} --client-id c{k}")
                        before = wt_log_stats()
                        at = time.time() + 5
                        jobs = [
                            pool.submit(
                                h.sh,
                                f"{client_bin} run {common} --client-id c{k} --keep-data --duration {a.seconds} "
                                f"--start-at {at} --seed {p * 10 + k} --out {work}/r{k}.json >/dev/null && cat {work}/r{k}.json",
                            )
                            for k, h in enumerate(clients)
                        ]
                        reports = [json.loads(j.result()) for j in jobs]
                        after = wt_log_stats()
                        load = server.sh("uptime").strip()
                        errors = sum(r["totals"]["errors"] for r in reports) + sum(
                            len(r["worker_failures"]) for r in reports
                        )
                        ops = sum(r["totals"]["ops_per_sec"] for r in reports)
                        if errors or ops <= 0:
                            raise SystemExit(
                                f"ABORT: {cell} {arm} pass {p}: errors={errors} ops/s={ops}"
                            )
                        row = {
                            "pass": p, "cell": cell, "arm": arm, "writers": writers,
                            "ops_per_sec": ops, "errors": errors,
                            "client_cpu_busy_pct": [r["client_cpu_busy_pct"] for r in reports],
                            "server_load": load,
                            "wal": {k: after[k] - before.get(k, 0) for k in after if k.startswith("log ")},
                        }  # fmt: skip
                        for op in ("insert", "update"):
                            if mix.find(op) < 0:
                                continue
                            counts: dict[int, int] = {}
                            total = 0
                            for r in reports:
                                hist = r["ops"][op]["hist"]
                                total += hist["total"]
                                for idx, n in hist["counts"].items():
                                    counts[int(idx)] = counts.get(int(idx), 0) + n
                            row[op] = {
                                q: round(percentile(counts, total, v), 3)
                                for q, v in (("p50_ms", 50), ("p99_ms", 99), ("p99.9_ms", 99.9))
                            }
                            row[op]["max_ms"] = (
                                max(r["ops"][op]["hist"]["max_us"] for r in reports) / 1000
                            )
                        row["store_kb_end"] = int(server.sh(f"du -sk {store} | cut -f1").split()[0])
                        # a server that logged an error during the run is a failed trial
                        bad = server.sh(
                            f'grep -c -i -E \'WT_PANIC|Bad address|"s":"(E|F)"\' {slog} || true'
                        ).strip()
                        if bad not in ("0", ""):
                            raise SystemExit(
                                f"ABORT: {cell} {arm} pass {p}: server log has {bad} error lines"
                            )
                        rows.append(row)
                        a.out.write_text(json.dumps({"meta": meta, "rows": rows}, indent=1))
                        key = "insert" if "insert" in row else "update"
                        print(
                            f"{p} {cell:22} {arm:7} {ops:>9,.0f} ops/s  {key} p99 {row[key]['p99_ms']} p99.9 {row[key]['p99.9_ms']} ms  store {row['store_kb_end'] // 1024} MB",
                            flush=True,
                        )
    finally:
        stop_server()
    meta["loadavg_end"] = server.sh("uptime").strip()
    a.out.write_text(json.dumps({"meta": meta, "rows": rows}, indent=1))
    print("COMPLETE", len(rows), "trials", flush=True)


if __name__ == "__main__":
    main()
