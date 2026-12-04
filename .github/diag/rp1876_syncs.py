"""RP-1876 (diagnostic only): which syncs does one CREATE TABLE make?

Attaches strace to a running secantusd-pg around four phases and counts
fsync / fdatasync / sync_file_range / syncfs / msync per phase, with the
file each one hit; then one CREATE TABLE in a block under `strace -k` for
the stack of each sync."""

from __future__ import annotations

import collections
import re
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path.cwd()))
from tests.test_rust_pgserver_slice import _Server  # noqa: E402

OUT = Path(sys.argv[1])
OUT.mkdir(parents=True, exist_ok=True)
SYNCS = "fsync,fdatasync,sync_file_range,syncfs,msync,sync"


def traced(pid: int, name: str, run, stack: bool = False) -> None:
    log = OUT / f"{name}.strace"
    cmd = ["sudo", "strace", "-f", "-y", "-tt", "-T", "-p", str(pid), "-e", f"trace={SYNCS},openat,mkdir,rename,unlink", "-o", str(log)]
    if stack:
        cmd.insert(2, "-k")
    st = subprocess.Popen(cmd, stderr=subprocess.DEVNULL)
    time.sleep(1.5)
    t0 = time.monotonic()
    n = run()
    dt = time.monotonic() - t0
    time.sleep(0.5)
    st.terminate()
    st.wait()
    text = log.read_text(errors="replace")
    lines = text.splitlines()
    syncs = [l for l in lines if re.search(r"\b(fsync|fdatasync|sync_file_range|syncfs|msync|sync)\(", l)]
    per_file = collections.Counter()
    wait = 0.0
    for l in syncs:
        m = re.search(r"\((\d+)<([^>]*)>", l)
        call = re.search(r"\b(\w+)\(", l.split(" ", 2)[-1])
        per_file[(call.group(1) if call else "?", re.sub(r"\d{3,}", "N", m.group(2)) if m else "?")] += 1
        t = re.search(r"<(\d+\.\d+)>$", l)
        if t:
            wait += float(t.group(1))
    creates = sum(1 for l in lines if "openat(" in l and "O_CREAT" in l)
    print(f"=== {name}: {n} statements in {dt*1000:.0f} ms; {len(syncs)} syncs, {wait*1000:.1f} ms inside them; {creates} O_CREAT opens", flush=True)
    for (call, f), c in per_file.most_common(25):
        print(f"   {c:5d}  {call:16s} {f}")
    if stack:
        print("--- stacks (first 6 syncs)")
        shown, cur, keep = 0, [], False
        for l in lines:
            if re.search(r"\b(fsync|fdatasync|sync_file_range|syncfs)\(", l):
                if shown >= 6:
                    break
                shown += 1
                keep = True
                print(l)
                continue
            if keep and l.startswith(" > "):
                if len(cur) < 30:
                    print("   ", l.strip()[:200])
                    cur.append(l)
                continue
            if keep:
                keep, cur = False, []


def block(conn, prefix: str, n: int) -> int:
    with conn.transaction():
        for i in range(n):
            conn.execute(f"CREATE TABLE {prefix}_{i} (a int, b text)")
    return n


def auto(conn, prefix: str, n: int) -> int:
    for i in range(n):
        conn.execute(f"CREATE TABLE {prefix}_{i} (a int, b text)")
    return n


def main() -> None:
    home = OUT / "store"
    home.mkdir(exist_ok=True)
    with _Server(home) as srv, srv.connect() as c:
        pid = srv.proc.pid
        print("server pid", pid, flush=True)
        c.execute("CREATE TABLE warm (a int)")
        traced(pid, "block16_empty_nocommit_inside", lambda: _inside(c, "e", 16))
        traced(pid, "the_commit_alone", lambda: (c.execute("COMMIT"), 1)[1])
        traced(pid, "block16_empty", lambda: block(c, "b0", 16))
        traced(pid, "auto16_empty", lambda: auto(c, "a0", 16))
        auto(c, "grow", 400)
        traced(pid, "block16_400", lambda: block(c, "b4", 16))
        traced(pid, "auto16_400", lambda: auto(c, "a4", 16))
        traced(pid, "block1_stack", lambda: block(c, "s", 1), stack=True)
        # Timing beside a disk load, as RP-1876 was seen.
        dd = [subprocess.Popen(["bash", "-c", f"while :; do dd if=/dev/zero of={OUT}/dd{i} bs=64k count=64 oflag=dsync 2>/dev/null; done"]) for i in range(2)]
        try:
            for name in ("block16_400_ddload",):
                traced(pid, name, lambda: block(c, "bd", 16))
            for r in range(3):
                costs = []
                with c.transaction():
                    for i in range(16):
                        t = time.monotonic()
                        c.execute(f"CREATE TABLE t{r}_{i} (a int, b text)")
                        costs.append((time.monotonic() - t) * 1000)
                print("ddload block costs ms:", " ".join(f"{x:.1f}" for x in costs), flush=True)
        finally:
            for p in dd:
                p.kill()


_hold = {}


def _inside(c, prefix: str, n: int) -> int:
    """The block's statements, traced, with the COMMIT left out of the trace."""
    c.execute("BEGIN")
    for i in range(n):
        c.execute(f"CREATE TABLE {prefix}_{i} (a int, b text)")
    _hold["c"] = c
    return n


if __name__ == "__main__":
    main()
