"""After a reset: is every acknowledged write in the store, and is it sound?

    checker.py URI ACKS

Prints one JSON object.
"""

import collections
import json
import sys
from pathlib import Path

from pymongo import MongoClient


def main() -> None:
    db = MongoClient(sys.argv[1], serverSelectionTimeoutMS=60000).hr
    acks = collections.defaultdict(set)
    counters: dict[int, int] = {}
    errors, total = [], 0
    for line in Path(sys.argv[2]).read_text().splitlines(keepends=True):
        if not line.endswith("\n"):
            continue
        part = line.split()
        if part[0] == "E":
            errors.append(line.strip())
            continue
        op, w, s = part[0], int(part[1]), int(part[2])
        total += 1
        if op == "u":
            counters[w] = max(counters.get(w, 0), s)
        else:
            acks[op].add((w, s))

    def ids(name: str) -> set:
        return {tuple(map(int, d["_id"].split("-"))) for d in db[name].find({}, {"_id": 1})}

    ins, t1, t2 = ids("ins"), ids("t1"), ids("t2")
    stored = {d["_id"]: d["s"] for d in db.counters.find()}
    lost_ins = {k for k in acks["i"] if k[1] % 16 != 8} - ins
    lost_txn = (acks["t"] - t1) | (acks["t"] - t2)
    behind = {w: (stored.get(w, 0), s) for w, s in counters.items() if stored.get(w, 0) < s}
    out = {
        "acked": total,
        "writer_errors": errors[:5],
        "lost_inserts": len(lost_ins),
        "lost_transactions": len(lost_txn),
        "lost_updates": len(behind),
        "lost_deletes": len(acks["d"] & ins),
        "torn_transactions": len(t1 ^ t2),
        "stored_beyond_acks": len(ins - acks["i"]),
        "examples": sorted(lost_ins)[:3] + sorted(lost_txn)[:3] + list(behind.items())[:3],
        "invalid": {},
    }
    # The index must give the same documents as the collection.
    by_index = db.ins.find({}, {"_id": 0, "w": 1, "s": 1}).hint([("w", 1), ("s", 1)])
    out["index_differs"] = len({(d["w"], d["s"]) for d in by_index} ^ ins)
    for name in ("ins", "counters", "t1", "t2"):
        r = db.command("validate", name, full=True)
        if not r["valid"] or r.get("errors") or r.get("warnings"):
            out["invalid"][name] = {k: r.get(k) for k in ("valid", "errors", "warnings")}
    db.after.replace_one({"_id": 1}, {"_id": 1}, upsert=True)
    out["writable_after"] = db.after.count_documents({}) == 1
    print(json.dumps(out))


if __name__ == "__main__":
    main()
