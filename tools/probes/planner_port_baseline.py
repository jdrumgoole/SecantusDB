"""The planner port's baseline (`tasks/plan-pg-planner-port.md`, slice 1).

Runs each single-table scenario of `tests/backlog/test_rp_explain_costs.py`
against `secantusd-pg` under `SECANTUS_PG_PLANNER=diff` and sorts every
EXPLAIN by its node lines (each line with a `cost=`; quals are not drawn by
the port yet) against PostgreSQL 15's expected lines:

- both match: the old planner and the port draw PostgreSQL's plan;
- FIX: only the port does;
- REGRESSION: only the old planner does;
- both wrong;
- not routed / declined: the port left it to the old planner, and why.

A scenario that joins, groups, reads a subquery or set operation, or
whose expected plan prints no costs is skipped before it runs: the port
routes none of them.

Run from a checkout whose debug `secantusd-pg` is built:

    uv run python tools/probes/planner_port_baseline.py --jobs 4 --out .scratch/baseline

It writes `rows.json` (every compared scenario) to `--out` and prints the
tally and each scenario that is not "both match".
"""

from __future__ import annotations

import argparse
import collections
import json
import re
import shutil
import sys
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

_SKIP = re.compile(
    r" join |\(select|\( select| union | intersect | except |group by|over \(|over w"
    r"|distinct|^explain[^s]*with |\(values"
)


def _nodes(lines: list[str]) -> list[str]:
    return [line.strip() for line in lines if "cost=" in line]


def _candidate(query: str, expected: list[str]) -> bool:
    q = " ".join(query.lower().split())
    if not _nodes(expected) or not q.startswith("explain"):
        return False
    if "analyze" in q.split(" select")[0] or _SKIP.search(q):
        return False
    source = re.search(r" from (.*?)( where | order by | limit | offset | for |$)", q)
    return bool(source) and "," not in source.group(1) and "(" not in source.group(1)


def _worker(args: tuple[int, int, str]) -> tuple[collections.Counter[str], list[dict[str, Any]]]:
    from tests.backlog.test_rp_batch26 import _dsn
    from tests.backlog.test_rp_explain_costs import SCENARIOS, fresh_db, run
    from tests.test_rust_pgserver_slice import _Server

    k, n, out = args
    here = Path(out)
    diff = (here / f"diff{k}.jsonl").resolve()
    diff.unlink(missing_ok=True)
    store = here / f"store{k}"
    shutil.rmtree(store, ignore_errors=True)
    store.mkdir(parents=True)
    tally: collections.Counter[str] = collections.Counter()
    rows: list[dict[str, Any]] = []
    env = {"SECANTUS_PG_PLANNER": "diff", "SECANTUS_PG_PLANNER_DIFF_FILE": str(diff)}
    try:
        with _Server(store, env=env) as server:
            names = [n_ for n_, s in SCENARIOS.items() if _candidate(s[2], s[3])]
            for name in names[k::n]:
                item, setup, query, expected = SCENARIOS[name]
                before = len(diff.read_text().splitlines()) if diff.exists() else 0
                try:
                    old = run(fresh_db(_dsn(server)), setup, query)
                except Exception as e:  # the old planner's error is a result too
                    old = [f"ERROR {e}"]
                after = diff.read_text().splitlines() if diff.exists() else []
                recorded = [json.loads(line) for line in after[before:]]
                if not recorded:
                    tally["no diff line (not a SELECT)"] += 1
                    continue
                new = recorded[0]["new"]
                if "plan" not in new:
                    why = new.get("not_routed") or new.get("declined", "")
                    kind = "not routed" if "not_routed" in new else "declined"
                    tally[f"{kind} {why.split('(')[0]}"] += 1
                    continue
                exp = _nodes(expected)
                got = [line.strip() for line in new["plan"].strip().splitlines()]
                ok_new, ok_old = got == exp, _nodes(old) == exp
                cls = {
                    (True, True): "both match",
                    (True, False): "FIX",
                    (False, True): "REGRESSION",
                    (False, False): "both wrong",
                }[(ok_new, ok_old)]
                tally[cls] += 1
                rows.append(
                    {
                        "name": name,
                        "item": item,
                        "class": cls,
                        "pg": exp,
                        "old": _nodes(old),
                        "new": got,
                        "query": query,
                    }
                )
    finally:
        shutil.rmtree(store, ignore_errors=True)
    return tally, rows


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--out", default=".scratch/planner-baseline")
    args = parser.parse_args()
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    tally: collections.Counter[str] = collections.Counter()
    rows: list[dict[str, Any]] = []
    with ProcessPoolExecutor(args.jobs) as pool:
        for t, r in pool.map(_worker, [(k, args.jobs, str(out)) for k in range(args.jobs)]):
            tally.update(t)
            rows.extend(r)
    (out / "rows.json").write_text(json.dumps(rows, indent=1))
    for key, count in tally.most_common():
        print(f"{count:5} {key}")
    for r in sorted(rows, key=lambda r: (r["class"], r["name"])):
        if r["class"] != "both match":
            print(f"\n{r['class']}: {r['name']} ({r['item']})")
            print("  PostgreSQL:", " | ".join(r["pg"]))
            print("  old:       ", " | ".join(r["old"]))
            print("  port:      ", " | ".join(r["new"]))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
