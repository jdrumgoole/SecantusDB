"""RP-1876 (diagnostic only): the stack behind every sync of a block of
CREATE TABLEs, WiredTiger frames by name and the Rust ones resolved with
addr2line, aggregated."""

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
BIN = Path("crates/secantus-pg/target/debug/secantusd-pg").resolve()


def _loads() -> list[tuple[int, int, int]]:
    segs = []
    for line in subprocess.run(["readelf", "-lW", str(BIN)], capture_output=True, text=True).stdout.splitlines():
        f = line.split()
        if f and f[0] == "LOAD":
            segs.append((int(f[1], 16), int(f[2], 16), int(f[4], 16)))
    return segs


def resolve(addrs: set[str]) -> dict[str, str]:
    if not addrs:
        return {}
    segs = _loads()

    def vaddr(off: int) -> int:
        for o, v, size in segs:
            if o <= off < o + size:
                return off - o + v - 1
        return off - 1

    order = sorted(addrs)
    out = subprocess.run(["addr2line", "-f", "-C", "-e", str(BIN), *[hex(vaddr(int(a, 16))) for a in order]], capture_output=True, text=True).stdout.splitlines()
    names = out[0::2]
    return {a: re.sub(r"::h[0-9a-f]{16}$", "", n)[:140] for a, n in zip(order, names)}


def run(name: str, body, n_label: str) -> None:
    log = OUT / f"{name}.strace"
    with _Server(OUT / name) as srv, srv.connect() as c:
        c.execute("CREATE TABLE warm (a int)")
        body(c, warm=True)
        st = subprocess.Popen(["sudo", "strace", "-k", "-f", "-y", "-T", "-p", str(srv.proc.pid), "-e", "trace=fsync,fdatasync", "-o", str(log)], stderr=subprocess.DEVNULL)
        time.sleep(1.5)
        body(c, warm=False)
        time.sleep(0.5)
        st.terminate()
        st.wait()
    stacks: list[tuple[str, list[str]]] = []
    cur = None
    for line in log.read_text(errors="replace").splitlines():
        if re.search(r"\b(fsync|fdatasync)\(", line):
            m = re.search(r"\(\d+<([^>]*)>", line)
            f = re.sub(r"[0-9a-f]{4,}", "N", Path(m.group(1)).name) if m else "?"
            cur = (f, [])
            stacks.append(cur)
        elif line.startswith(" > ") and cur is not None:
            cur[1].append(line[3:].strip())
    addrs = set()
    for _, fr in stacks:
        for x in fr:
            if "secantusd-pg()" in x:
                a = re.search(r"\[(0x[0-9a-f]+)\]", x)
                if a:
                    addrs.add(a.group(1))
    names = resolve(addrs)

    def sig(fr: list[str]) -> str:
        parts = []
        for x in fr:
            m = re.search(r"secantusd-pg\(([^+)]+)\+", x)
            if m:
                parts.append(m.group(1))
                continue
            a = re.search(r"secantusd-pg\(\) \[(0x[0-9a-f]+)\]", x)
            if a:
                n = names.get(a.group(1), a.group(1))
                if any(k in n for k in ("tokio", "core::ops", "std::", "alloc::", "futures", "pgwire::")):
                    continue
                parts.append(n)
            if len(parts) >= 22:
                break
        return "\n        ".join(p for p in parts if p not in ("__posix_file_sync",))

    agg = collections.Counter((f, sig(fr)) for f, fr in stacks)
    print(f"=== {name}: {len(stacks)} syncs ({n_label})", flush=True)
    for (f, s), c in agg.most_common(30):
        print(f"  {c:4d} x {f}\n        {s}\n")


def block(c, warm: bool) -> None:
    p = "w" if warm else "b"
    with c.transaction():
        for i in range(8):
            c.execute(f"CREATE TABLE {p}_{i} (a int, b text)")


def auto(c, warm: bool) -> None:
    p = "w" if warm else "b"
    for i in range(8):
        c.execute(f"CREATE TABLE {p}_{i} (a int, b text)")


run("block8", block, "8 CREATE TABLEs in one block, COMMIT included")
run("auto8", auto, "8 CREATE TABLEs in autocommit")
