"""Randomised comparison of `explain`'s candidate PLAN LIST against mongod.

RM-852 / RM-1105 / RM-1108 / RM-1109 were all found this way: a random set of
indexes (single, compound, and a multikey `t`), a random `$or` query with
clauses beside it, optionally one sorted key; each server explains it at
`queryPlanner` and the plan multisets (winning plan plus rejected plans, as
shapes such as `FETCH[OR[IXSCAN(a_1),IXSCAN(t_1_a_1)]]`, `OR` and `AND_SORTED`
inputs unordered) must be equal.

    PROBE_MONGOD=mongodb://127.0.0.1:27041 \
    PROBE_SERVER=mongodb://127.0.0.1:27018 \
    python tools/probes/plan_list_fuzz.py [--shapes 1800] [--seed 1] [--sort] \
        [--shape rooted|beside|and|any] [--overlap]

Prints each differing shape (the indexes, the query, the sort and both plan
lists) and a count; exit status 1 when any differ. `--sort` sorts every shape
by a random one of a, b, c, d. A seed makes a run repeatable, so a fix is
checked against the shapes that failed. Documents: every field takes seven
values, `t` is an array of two.
"""

from __future__ import annotations

import argparse
import os
import random
import sys

import pymongo

FIELDS = ["a", "b", "c", "d"]
DB = "plan_list_fuzz"


def shape(plan: dict) -> str:
    stage = plan["stage"]
    if "indexName" in plan:
        return f"{stage}({plan['indexName']})"
    kids = plan.get("inputStages") or ([plan["inputStage"]] if "inputStage" in plan else [])
    inner = [shape(k) for k in kids]
    if stage in ("OR", "AND_SORTED"):
        inner.sort()
    return f"{stage}[{','.join(inner)}]"


def docs() -> list[dict]:
    return [
        {
            "_id": i,
            "a": i % 7,
            "b": (i // 7) % 7,
            "c": (i // 3) % 7,
            "d": (i * 5) % 7,
            "t": [i % 7, (i // 2) % 7],
        }
        for i in range(300)
    ]


def leaf(rng: random.Random, field: str | None = None) -> dict:
    f = field or rng.choice([*FIELDS, "t"])
    kind = rng.choice(["eq", "eq", "gt", "lt", "range", "in"])
    v = rng.randrange(7)
    if kind == "eq":
        return {f: v}
    if kind == "gt":
        return {f: {"$gt": rng.randrange(5)}}
    if kind == "lt":
        return {f: {"$lt": rng.randrange(2, 7)}}
    if kind == "range":
        lo = rng.randrange(4)
        return {f: {"$gte": lo, "$lt": lo + rng.randrange(1, 4)}}
    return {f: {"$in": rng.sample(range(7), 2)}}


def conj(rng: random.Random) -> dict:
    out: dict = {}
    for _ in range(rng.choice([1, 1, 2])):
        out.update(leaf(rng))
    return out


def make_shape(
    rng: random.Random, kind: str, sort: bool, overlap: bool = False
) -> tuple[list, dict, dict | None]:
    indexes: list = []
    for _ in range(rng.randrange(3, 7)):
        fields = rng.sample([*FIELDS, "t"], rng.choice([1, 1, 2]))
        keys = [(f, 1) for f in fields]
        if keys not in indexes:
            indexes.append(keys)
    branches = [conj(rng) for _ in range(rng.choice([2, 2, 3]))]
    q: dict = {"$or": branches}
    k = kind if kind != "any" else rng.choice(["rooted", "beside", "beside", "and"])
    named = {f for b in branches for f in b}
    if k in ("beside", "and"):
        # A clause beside the `$or` on a field its branches also name is a
        # separate shape (RM-1105); `--overlap` keeps those.
        for _ in range(rng.choice([1, 1, 2])):
            free = [f for f in [*FIELDS, "t"] if overlap or f not in named | set(q)]
            if free:
                q.update(leaf(rng, rng.choice(free)))
    if k == "and":
        q = {**{key: v for key, v in q.items() if key != "$or"}, **conj(rng)}
        if rng.random() < 0.5:
            q["$or"] = branches
    return indexes, q, ({rng.choice(FIELDS): 1} if sort else None)


def plans(client: pymongo.MongoClient, indexes: list, q: dict, sort: dict | None) -> list[str]:
    col = client[DB].c
    col.drop_indexes()
    for keys in indexes:
        col.create_index(keys)
    cmd: dict = {"find": "c", "filter": q}
    if sort:
        cmd["sort"] = sort
    try:
        got = client[DB].command("explain", cmd, verbosity="queryPlanner")["queryPlanner"]
    except pymongo.errors.PyMongoError as e:
        return [f"ERROR {e.__class__.__name__}: {e}"[:200]]
    return sorted(shape(p) for p in [got["winningPlan"], *got.get("rejectedPlans", [])])


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--shapes", type=int, default=600)
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--sort", action="store_true")
    ap.add_argument(
        "--overlap", action="store_true", help="clauses beside the $or may name its fields"
    )
    ap.add_argument("--shape", default="any", choices=["rooted", "beside", "and", "any"])
    args = ap.parse_args()
    ref = pymongo.MongoClient(os.environ.get("PROBE_MONGOD", "mongodb://127.0.0.1:27041"))
    us = pymongo.MongoClient(os.environ.get("PROBE_SERVER", "mongodb://127.0.0.1:27018"))
    for c in (ref, us):
        c.drop_database(DB)
        c[DB].c.insert_many(docs())
    rng = random.Random(args.seed)
    bad = 0
    for n in range(args.shapes):
        indexes, q, sort = make_shape(rng, args.shape, args.sort, args.overlap)
        want, got = plans(ref, indexes, q, sort), plans(us, indexes, q, sort)
        if want != got:
            bad += 1
            print(f"--- shape {n}: indexes={indexes} sort={sort}\n    q={q}")
            print(f"    mongod: {want}\n    ours:   {got}")
    print(f"{bad} of {args.shapes} shapes differ (seed {args.seed}, sort={args.sort})")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
