"""Spread audit for ``bench/results/concurrency.json``.

Contention from another process (a parallel gauge, a build) that arrives
part-way through a refresh degrades whole interleaved passes, and the
median of three does not protect against it: two refreshes on 2026-08-02
were poisoned 10-30x, mongod itself reading 10.5k docs/s against its
healthy 104k. So every ``runs_docs_per_sec`` cell (one server at one
writer count, one value per run) is checked: a max/min ratio above
``MAX_SPREAD`` flags the cell, and ``invoke concurrency-refresh`` refuses
to render the graphs from a flagged file.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

MAX_SPREAD = 2.5


def audit(payload: dict, max_spread: float = MAX_SPREAD) -> list[str]:
    """Return one line per cell whose spread exceeds ``max_spread``."""
    writers = payload.get("meta", {}).get("writers", [])
    flagged: list[str] = []
    for server, data in payload.get("servers", {}).items():
        for i, runs in enumerate(data.get("runs_docs_per_sec", [])):
            label = f"{server} @ {writers[i] if i < len(writers) else i} writers"
            if len(runs) < 2:
                continue
            lo, hi = min(runs), max(runs)
            if lo <= 0:
                flagged.append(f"{label}: a run measured {lo} docs/s ({runs})")
            elif hi / lo > max_spread:
                flagged.append(f"{label}: spread {hi / lo:.1f}x > {max_spread}x ({runs})")
    return flagged


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--results", default="bench/results/concurrency.json")
    ap.add_argument("--max-spread", type=float, default=MAX_SPREAD)
    args = ap.parse_args(argv)
    flagged = audit(json.loads(Path(args.results).read_text()), args.max_spread)
    if flagged:
        print("concurrency spread audit FAILED: the box was not quiet for the whole run.")
        for line in flagged:
            print(f"  {line}")
        print("Re-run on a quiet box, or keep the previously committed numbers.")
        return 1
    print("concurrency spread audit passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
