"""scratch probe (never committed)"""
import json, os
import pytest
from tests.backlog.opdebug import logged
from tests.mongod_live.test_yield_iterations import servers, _set, _seed

CASES = json.loads(os.environ.get("YP", "[]"))

def full(client, is_mongod, n, index, op):
    lines, entries = logged(client, is_mongod, lambda db: _seed(db, n, index), op, prefix="yp")
    out=[]
    for _, a in lines:
        q=a.get("queues",{}).get("execution")
        out.append({"cmd": next(iter(a.get("command",{})),""), "y": a.get("numYields"), "adm": (q or {}).get("admissions") if isinstance(q,dict) else q, "kx": a.get("keysExamined"), "dx": a.get("docsExamined"), "chk": a.get("numInterruptChecks")})
    return out, [e.get("numYield") for e in entries]

@pytest.mark.parametrize("case", CASES, ids=lambda c: json.dumps(c)[:80])
def test_p(servers, case):
    _set(servers, case["it"])
    kind = case["kind"]
    if kind == "agg":
        kw = {"batchSize": case["batch"]} if case.get("batch") else {}
        op = lambda db: list(db.c.aggregate(case["p"], **kw))
    elif kind == "upd":
        op = lambda db: db.c.update_one(case.get("q", {"y": 1}), {"$set": {"z": 1}})
    elif kind == "updm":
        op = lambda db: db.c.update_many(case.get("q", {"y": 1}), {"$set": {"z": 1}})
    elif kind == "del":
        op = lambda db: db.c.delete_one(case.get("q", {"y": 1}))
    elif kind == "fam":
        op = lambda db: db.c.find_one_and_update(case.get("q", {"y": 1}), {"$set": {"z": 1}})
    for n in case["n"]:
        r = full(servers["rust"], False, n, case.get("index", False), op)
        m = full(servers["mongod"], True, n, case.get("index", False), op)
        print("\nYP", json.dumps(case["p"] if kind=="agg" else case), "it", case["it"], "n", n, "OK" if r==m else "DIFF")
        if r != m or case.get("show"):
            print("  mongod", m); print("  rust  ", r)
