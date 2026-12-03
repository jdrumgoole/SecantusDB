"""DIAGNOSTIC (never merged): where the first collation query after a
CREATE TABLE spends the time it gains at 3,200 tables (RP-1100), on CI's
runner, the one where RP-1073's check keeps failing.

Two servers, one empty and one grown to 3,200 tables. On each, the same
QUERIES rounds of RP-1073's `_first_collation` (a CREATE TABLE, then the
timed query), with `perf record` attached to that server's process. The
sample counts per symbol, inclusive and self, are then diffed large minus
small: the same work on both, at the same rate, so a symbol's gain is the
time it grows with the schema.
"""

from __future__ import annotations

import collections
import os
import signal
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, os.getcwd())

from tests.backlog.test_rp_catalog_latency import COLLATION_QUERY, _grow  # noqa: E402
from tests.test_rust_pgserver_slice import _Server  # noqa: E402

QUERIES = int(os.environ.get("RP1100_QUERIES", "300"))
#: `block`: RP-1765's shape, sixteen CREATE TABLEs in one BEGIN ... COMMIT
#: at 0 against 400 tables, sampled while the statements run (not the
#: COMMIT); otherwise RP-1073's first collation query after DDL.
MODE = os.environ.get("RP1100_MODE", "query")
TABLES = 400 if MODE == "block" else 3200


CTL = None


def perf_ctl(cmd: str) -> None:
    """Switch perf's sampling on or off, waiting for its ack."""
    if CTL is None:
        return
    ctl, ack = CTL
    ctl.write(cmd + "\n")
    ctl.flush()
    ack.readline()


def first_collation(conn, table: str) -> float:
    conn.execute(f'CREATE TABLE {table} (v text COLLATE "C")')
    query = COLLATION_QUERY.replace("'rp_cx'", f"'{table}'")
    perf_ctl("enable")
    start = time.monotonic()
    assert conn.execute(query).fetchall() == [("v", "C")]
    took = time.monotonic() - start
    perf_ctl("disable")
    return took


def block_round(conn, prefix: str) -> float:
    took = 0.0
    with conn.transaction():
        for i in range(16):
            perf_ctl("enable")
            start = time.monotonic()
            conn.execute(f"CREATE TABLE {prefix}_{i} (a int, b text)")
            took += time.monotonic() - start
            perf_ctl("disable")
    return took / 16


def stacks(data: Path) -> list[list[str]]:
    """Each sample's stack, leaf first, from `perf script`."""
    out = subprocess.run(
        ["perf", "script", "-i", str(data), "-F", "tid,ip,sym,dso", "--no-inline"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    result, cur = [], []
    for line in out.splitlines():
        if not line.strip():
            continue
        if line.strip().isdigit():
            # A sample's header line (its tid): a new stack starts.
            if cur:
                result.append(cur)
            cur = []
            continue
        parts = line.strip().split(None, 1)
        sym = parts[1] if len(parts) > 1 else "[unknown]"
        name, _, dso = sym.rpartition(" (")
        name = name.split("+0x")[0]
        if name == "[unknown]":
            name = f"[unknown] ({dso}"
        cur.append(name)
    if cur:
        result.append(cur)
    return result


def counts(samples: list[list[str]]) -> tuple[collections.Counter, collections.Counter]:
    inclusive: collections.Counter = collections.Counter()
    own: collections.Counter = collections.Counter()
    for st in samples:
        if st:
            own[st[0]] += 1
        for s in set(st):
            inclusive[s] += 1
    return inclusive, own


def profile(name: str, tables: int, root: Path) -> tuple[Path, list[float]]:
    home = root / name
    home.mkdir()
    data = root / f"{name}.data"
    with _Server(home) as server, server.connect() as conn:
        _grow(conn, "g", tables)
        for i in range(10):
            (block_round if MODE == "block" else first_collation)(conn, f"w_{i}")
        pid = server.proc.pid
        # Sampling only while the timed query runs (`--control`, started
        # disabled), when RP1100_QUERY_ONLY is set; else the whole round.
        query_only = os.environ.get("RP1100_QUERY_ONLY") == "1"
        extra = []
        if query_only:
            ctl_path, ack_path = root / f"{name}.ctl", root / f"{name}.ack"
            os.mkfifo(ctl_path)
            os.mkfifo(ack_path)
            extra = ["-D", "-1", "--control", f"fifo:{ctl_path},{ack_path}"]
        perf = subprocess.Popen(
            ["perf", "record", "-F", "4000", "--call-graph", "fp", *extra,
             "-p", str(pid), "-o", str(data)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        time.sleep(2)
        global CTL
        if query_only:
            CTL = (open(ctl_path, "w"), open(ack_path))
        run = block_round if MODE == "block" else first_collation
        times = [run(conn, f"p_{i}") for i in range(QUERIES)]
        CTL = None
        perf.send_signal(signal.SIGINT)
        _, err = perf.communicate(timeout=300)
        print(f"perf {name}: {err.strip()[-300:]}", flush=True)
    return data, times


def main() -> None:
    root = Path(tempfile.mkdtemp(prefix="rp1100-", dir=os.environ.get("RUNNER_TEMP")))
    small, st = profile("small", 0, root)
    large, lt = profile("large", TABLES, root)
    print(
        f"timed under perf: median {statistics.median(st) * 1000:.2f} ms with no other "
        f"table, {statistics.median(lt) * 1000:.2f} ms with {TABLES}",
        flush=True,
    )
    si, so = counts(stacks(small))
    li, lo = counts(stacks(large))
    print(f"samples: small {sum(so.values())}, large {sum(lo.values())}")
    for title, a, b, n in (("INCLUSIVE", si, li, 150), ("SELF", so, lo, 80)):
        print(f"\n=== {title} samples gained, large minus small (large, small)")
        gain = {k: b.get(k, 0) - a.get(k, 0) for k in set(a) | set(b)}
        for k, g in sorted(gain.items(), key=lambda kv: -kv[1])[:n]:
            print(f"{g:+7d} {b.get(k, 0):7d} {a.get(k, 0):7d}  {k[:220]}")


main()
