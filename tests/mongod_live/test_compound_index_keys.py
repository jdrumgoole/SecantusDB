"""The keys of a compound index, against mongod.

mongod's B-tree key generator keys fields that share an array element by
element (`{items.sku: 1, items.qty: 1}` has one key an element), not every
value of one with every value of the other. A server that does the second
holds keys no document has, refuses documents a unique index accepts and,
stopping at some count, loses documents from the index.

Keys are compared through what a client can see of them: `validate`'s count,
the multikey paths, which writes a unique index takes, and what each query
finds through the index. Measured on 8.2.11, 2026-12-29."""

from __future__ import annotations

import random
from typing import Any

from bson.son import SON
from pymongo.errors import OperationFailure

from tests.mongod_live.conftest import same

_GEO = {"type": "Point", "coordinates": [1, 1]}
_SPHERE = ("g", "2dsphere")


def _attempt(call: Any) -> Any:
    try:
        call()
    except OperationFailure as e:
        return e.code
    return "ok"


def _find(coll: Any, query: Any, hint: str) -> Any:
    try:
        return sorted(d["_id"] for d in coll.find(query, {"_id": 1}).hint(hint))
    except OperationFailure as e:
        return ["error", e.code]


def _paths(coll: Any, hint: str) -> Any:
    try:
        plan = coll.find({}).hint(hint).explain()["queryPlanner"]["winningPlan"]
    except OperationFailure as e:
        # A compound wildcard index cannot be hinted by an empty query.
        return e.code
    while "inputStage" in plan and "multiKeyPaths" not in plan:
        plan = plan["inputStage"]
    return dict(plan.get("multiKeyPaths", {}))


def _state(db: Any, name: str) -> Any:
    """What the store says of the index `i` of `db.name`."""
    report = db.command("validate", name)
    return [report["valid"], report["keysPerIndex"].get("i"), _paths(db[name], "i")]


def _pairs(n: int, *fields: str) -> list[dict[str, int]]:
    return [{f: i for f in fields} for i in range(n)]


def _keys(*paths: str) -> list[tuple[str, int]]:
    return [(p, 1) for p in paths]


# (name, index key, index options, documents)
SHAPES: list[tuple[str, list[tuple[str, Any]], dict[str, Any], list[dict[str, Any]]]] = [
    ("pairs", _keys("a.x", "a.y"), {}, [{"a": _pairs(150, "x", "y")}, {"a": {"x": 1, "y": 1}}]),
    ("triples", _keys("a.x", "a.y", "a.z"), {}, [{"a": _pairs(25, "x", "y", "z")}]),
    ("lacking", _keys("a.x", "a.y"), {}, [{"a": [{"x": 1}, {"y": 2}, {}, 3, {"x": None}]}]),
    ("sparse_lacking", _keys("a.x", "a.y"), {"sparse": True}, [{"a": [{"x": 1}, {"y": 2}, {}]}]),
    ("sparse_levels", _keys("a.x", "b"), {"sparse": True}, [{"a": [{}], "b": 1}, {"a": [5]}]),
    ("empty", _keys("a.x", "a.y"), {}, [{"a": []}, {"a": [{"x": []}]}, {}, {"a": [[]]}]),
    ("empty_beside", _keys("a.x", "b", "a.y"), {}, [{"a": {"x": 1}, "b": []}]),
    ("apart", _keys("a.x", "a.y"), {}, [{"a": [{"x": [1, 2], "y": 3}, {"x": 4, "y": [5, 6]}]}]),
    ("nested", _keys("a.x", "a.y"), {}, [{"a": [[{"x": 1}], {"y": 2}]}]),
    ("whole_and_leaf", _keys("a", "a.x"), {}, [{"a": [1, {"x": 2}]}, {"a": [{"x": [1, 2]}, 3]}]),
    ("deep", _keys("a.b.c", "a.b.d", "a.e"), {}, [{"a": [{"b": _pairs(3, "c", "d"), "e": 9}]}]),
    ("position", _keys("a.0", "a.x"), {}, [{"a": [{"x": 1}, {"x": 2}]}, {"a": [[1, 2], [3]]}]),
    ("through_position", _keys("a.0.x", "a.y"), {}, [{"a": [{"x": 1, "y": 2}, {"y": 3}]}]),
    ("nested_position", _keys("a.0.x", "b"), {}, [{"a": [[{"x": 1}, {"x": 2}]], "b": 1}]),
    ("two_positions", _keys("a.0.0", "a.0.1"), {}, [{"a": [[1, 2]]}]),
    ("number_names", _keys("a.0", "b"), {}, [{"a": {"0": 1}, "b": 2}]),
    ("ambiguous", _keys("a.0", "b"), {}, [{"a": [{"0": 5}], "b": 1}]),
    ("parallel", _keys("a.x", "b"), {}, [{"a": [{"x": 1}], "b": [1, 2]}]),
    ("parallel_within", _keys("a.x", "a.y"), {}, [{"a": [{"x": [1], "y": [2]}]}]),
    ("many", _keys("a", "b"), {}, [{"a": list(range(20000)), "b": 1}]),
    ("hashed", [("h", "hashed"), ("a.x", 1)], {}, [{"a": {"x": 1}}, {"a": [{"x": 1}]}]),
    ("sphere", [_SPHERE, *_keys("a.x", "a.y")], {}, [{"g": _GEO, "a": [{"x": 1}, {"y": 2}]}]),
    ("product", [_SPHERE, *_keys("a.x", "a.y")], {}, [{"g": _GEO, "a": _pairs(4, "x", "y")}]),
    ("sphere_empty", [_SPHERE, *_keys("a.x")], {}, [{"g": _GEO, "a": [{"x": []}, {"x": 3}]}]),
    ("sphere_position", [_SPHERE, *_keys("a.0")], {}, [{"g": _GEO, "a": [[1, 2], 3]}]),
    (
        "sphere_limit",
        [_SPHERE, *_keys("a", "b")],
        {},
        [
            {"g": _GEO, "a": list(range(1000)), "b": list(range(100))},
            {"g": _GEO, "a": list(range(1000)), "b": list(range(101))},
        ],
    ),
    ("wildcard_beside", _keys("a", "w.$**"), {}, [{"a": [1], "w": 1}, {"a": 1, "w": {"q": [1]}}]),
]


def _shape_answers(client: Any) -> Any:
    client.drop_database("compound_keys")
    db = client.compound_keys
    answers: dict[str, Any] = {}
    for name, key, options, docs in SHAPES:
        coll = db[name]
        coll.create_index(SON(key), name="i", **options)
        inserted = [
            _attempt(lambda c=coll, d=d, n=n: c.insert_one({"_id": n, **d}))
            for n, d in enumerate(docs)
        ]
        found = _state(db, name)
        # An index built over the documents holds what one maintained does.
        coll.drop_index("i")
        coll.create_index(SON(key), name="i", **options)
        answers[name] = [inserted, found, _state(db, name)]
        # Every key is taken out again.
        coll.update_many({}, {"$set": {"seen": 1}})
        answers[name].append(_state(db, name))
        coll.delete_many({})
        answers[name].append(_state(db, name)[:2])
    return answers


def test_each_shape_is_keyed_as_mongod_keys_it(rust_mongo: Any, mongod: Any) -> None:
    ours, theirs = _shape_answers(rust_mongo), _shape_answers(mongod)
    for name, *_ in SHAPES:
        same([name, ours[name]], [name, theirs[name]])


def _queries(client: Any) -> Any:
    client.drop_database("compound_queries")
    db = client.compound_queries
    db.c.create_index(_keys("a.x", "a.y"), name="i")
    db.c.insert_many(
        [
            {"_id": 1, "a": _pairs(150, "x", "y")},
            {"_id": 2, "a": {"x": 1, "y": 1}},
            {"_id": 3, "a": [{"x": 4}, {"y": 0}]},
        ]
    )
    queries: list[dict[str, Any]] = [
        {"a.x": 149, "a.y": 149},
        {"a.x": 4, "a.y": 0},
        {"a.x": 4, "a.y": {"$gt": -1, "$lt": 1}},
        {"a.x": {"$in": [4]}, "a.y": 0},
        {"a.y": 0, "a.x": {"$gte": 4}},
        {"a.x": 4, "a.y": None},
        {"$and": [{"a.x": 4}, {"a.y": 0}]},
        {"$or": [{"a.x": 4, "a.y": 0}, {"_id": 9}]},
        {"a": {"$elemMatch": {"x": 4, "y": 4}}},
        {"a": {"$elemMatch": {"x": 4, "y": 0}}},
        {"a": {"$elemMatch": {"x": 4}}, "a.y": 0},
    ]
    answers = []
    for q in queries:
        plan = db.c.find(q).hint("i").explain()["queryPlanner"]["winningPlan"]
        while "inputStage" in plan and "indexBounds" not in plan:
            plan = plan["inputStage"]
        answers.append(
            [
                _find(db.c, q, "i"),
                sorted(d["_id"] for d in db.c.find(q)),
                db.c.count_documents(q),
                dict(plan.get("indexBounds", {})),
            ]
        )
    f = {"a.x": 149, "a.y": 149}
    answers.append(db.c.update_one(f, {"$set": {"u": 1}}).matched_count)
    answers.append(db.c.delete_one(f).deleted_count)
    return answers


def test_two_fields_of_one_array_are_found_and_bounded(rust_mongo: Any, mongod: Any) -> None:
    same(_queries(rust_mongo), _queries(mongod))


def _unique(client: Any) -> Any:
    client.drop_database("compound_unique")
    db = client.compound_unique
    db.c.create_index(_keys("a.x", "a.y"), name="i", unique=True)
    db.s.create_index(_keys("a.x", "a.y"), name="i", unique=True, sparse=True)
    docs = [
        {"a": [{"x": 1, "y": 1}, {"x": 2, "y": 2}]},
        {"a": [{"x": 1, "y": 2}]},
        {"a": [{"x": 2, "y": 1}]},
        {"a": [{"x": 2, "y": 2}]},
        {"a": [{"x": 1}, {"y": 2}]},
        {"a": [{"x": 1}]},
        {"a": [{"y": 2}, {"x": 7}]},
    ]
    return [[_attempt(lambda d=d, c=c: c.insert_one(dict(d))) for d in docs] for c in (db.c, db.s)]


def test_a_unique_index_takes_what_mongods_takes(rust_mongo: Any, mongod: Any) -> None:
    same(_unique(rust_mongo), _unique(mongod))


_PATHS = ["a", "b", "a.x", "a.y", "a.0", "a.x.y", "a.0.x", "a.x.0", "b.x", "a.1"]


def _value(r: random.Random, depth: int) -> Any:
    k = r.random()
    if depth >= 3 or k < 0.4:
        return r.choice([0, 1, 2, 3, None])
    if k < 0.7:
        return [_value(r, depth + 1) for _ in range(r.choice([0, 1, 1, 2, 2, 3]))]
    out = {}
    for name in r.sample(["x", "y", "0"], r.choice([0, 1, 2, 2])):
        if name != "0" or r.random() < 0.3:
            out[name] = _value(r, depth + 1)
    return out


def _query(r: random.Random, paths: list[str]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for path in r.sample(paths, r.randint(1, len(paths))):
        v = r.choice([0, 1, 2, 3, None])
        out[path] = r.choice([v, v, {"$gte": r.randint(0, 2)}, {"$lt": r.randint(1, 3)}])
    return out


def _cases(seed: int, count: int) -> list[Any]:
    r = random.Random(seed)
    cases = []
    for _ in range(count):
        paths = r.sample(_PATHS, r.choice([2, 2, 2, 3]))
        docs = [{"_id": n, "a": _value(r, 0), "b": _value(r, 1)} for n in range(r.randint(1, 8))]
        options = {"sparse": r.random() < 0.3, "unique": r.random() < 0.25}
        cases.append((paths, options, docs, [_query(r, paths) for _ in range(8)]))
    return cases


def _random_answers(client: Any, cases: list[Any], check_scan: bool) -> Any:
    client.drop_database("compound_random")
    db = client.compound_random
    answers = []
    for at, (paths, options, docs, queries) in enumerate(cases):
        coll = db[f"c{at}"]
        coll.create_index(_keys(*paths), name="i", **options)
        inserted = [_attempt(lambda c=coll, d=d: c.insert_one(dict(d))) for d in docs]
        found = []
        for q in queries:
            through = _find(coll, q, "i")
            # A sparse index answers for what it holds only.
            if check_scan and not options["sparse"]:
                assert through == sorted(d["_id"] for d in coll.find(q, {"_id": 1})), (paths, q)
            found.append(through)
        answers.append([inserted, _state(db, coll.name), found])
        coll.drop()
    return answers


def test_random_documents_and_indexes(rust_mongo: Any, mongod: Any) -> None:
    cases = _cases(20261229, 300)
    ours = _random_answers(rust_mongo, cases, check_scan=True)
    theirs = _random_answers(mongod, cases, check_scan=False)
    for case, a, b in zip(cases, ours, theirs, strict=True):
        same([list(case[:3]), case[3], a], [list(case[:3]), case[3], b])
