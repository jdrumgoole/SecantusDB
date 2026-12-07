"""A clustered collection's plans, as mongod 8.2.11 names them.

A find on `_id` of a collection made with `clusteredIndex` reads the table
itself (the RecordId is the `_id`): a point read is
`EXPRESS_CLUSTERED_IXSCAN`, a range a `CLUSTERED_IXSCAN` bounded by
`minRecord` / `maxRecord` (measured on mongod 8.2.11, 2026-11-21). An open
end is the type bracket's end, not null: `{_id: {$gt: 1}}` has
`maxRecord: Infinity` (re-measured on mongod 8.2.11, 2026-11-26).
"""

from __future__ import annotations

import re
import uuid
from typing import Any

import pytest
from bson import Decimal128, MaxKey, MinKey

from tests.backlog.conftest import mongo_answer

_SPEC = {"key": {"_id": 1}, "unique": True, "name": "c"}


def _stage(client: Any, flt: dict) -> dict:
    db = client[f"cl_{uuid.uuid4().hex[:12]}"]
    db.create_collection("c", clusteredIndex=_SPEC)
    db.c.insert_many([{"_id": i, "x": i} for i in range(1, 6)])
    plan = db.c.find(flt).explain()["queryPlanner"]["winningPlan"]
    return {k: plan.get(k) for k in ("stage", "direction", "minRecord", "maxRecord")}


@pytest.mark.backlog_fixed("RM-739")
def test_an_id_point_read_is_an_express_clustered_scan(rust_mongo: Any) -> None:
    assert _stage(rust_mongo, {"_id": 3})["stage"] == "EXPRESS_CLUSTERED_IXSCAN"


@pytest.mark.backlog_fixed("RM-739")
def test_an_id_range_is_a_bounded_clustered_scan(rust_mongo: Any) -> None:
    assert _stage(rust_mongo, {"_id": {"$gt": 1}}) == {
        "stage": "CLUSTERED_IXSCAN",
        "direction": "forward",
        "minRecord": 1,
        "maxRecord": float("inf"),
    }


def _collection(client: Any, ids: Any = None) -> Any:
    db = client[f"cl_{uuid.uuid4().hex[:12]}"]
    db.create_collection("c", clusteredIndex=_SPEC)
    db.c.insert_many([{"_id": i, "x": i} for i in (range(1, 6) if ids is None else ids)])
    return db


def _leaf(stage: dict) -> dict:
    while "inputStage" in stage:
        stage = stage["inputStage"]
    return stage


# The plans of the other commands over an `_id` range, and what RM-739 left.
#
# mongod 8.2.11, 2026-11-26, five `_id`s 1..5: `count` of `{_id: {$gt: 1}}`
# is COUNT <- CLUSTERED_IXSCAN (minRecord 1, maxRecord Infinity), an `update`
# of the range UPDATE <- CLUSTERED_IXSCAN, a `delete` BATCHED_DELETE <-
# CLUSTERED_IXSCAN and a `distinct` over it a CLUSTERED_IXSCAN; `{_id: 2}`
# counts as COUNT <- CLUSTERED_IXSCAN too.
#
# This server planned them through an `_id_` index the collection does not
# have. Once RM-819 streamed a clustered collection that plan RAN: it read no
# entries, so a count was 0 and a delete removed nothing, until RM-816.


@pytest.mark.backlog_fixed("RM-816")
def test_a_count_over_an_id_range_reads_the_clustered_scan(rust_mongo: Any) -> None:
    db = _collection(rust_mongo)
    plan = db.command(
        {"explain": {"count": "c", "query": {"_id": {"$gt": 1}}}, "verbosity": "queryPlanner"}
    )["queryPlanner"]["winningPlan"]
    assert plan["stage"] == "COUNT"
    assert _leaf(plan)["stage"] == "CLUSTERED_IXSCAN"


@pytest.mark.backlog_fixed("RM-816")
def test_a_distinct_over_an_id_range_reads_the_clustered_scan(rust_mongo: Any) -> None:
    db = _collection(rust_mongo)
    plan = db.command(
        {
            "explain": {"distinct": "c", "key": "x", "query": {"_id": {"$gt": 1}}},
            "verbosity": "queryPlanner",
        }
    )["queryPlanner"]["winningPlan"]
    assert _leaf(plan)["stage"] == "CLUSTERED_IXSCAN"


@pytest.mark.backlog_fixed("RM-816")
def test_an_update_over_an_id_range_reads_the_clustered_scan(rust_mongo: Any) -> None:
    db = _collection(rust_mongo)
    update = {"q": {"_id": {"$gt": 1}}, "u": {"$set": {"x": 0}}, "multi": True}
    plan = db.command(
        {"explain": {"update": "c", "updates": [update]}, "verbosity": "queryPlanner"}
    )["queryPlanner"]["winningPlan"]
    assert plan["stage"] == "UPDATE"
    assert _leaf(plan)["stage"] == "CLUSTERED_IXSCAN"


@pytest.mark.backlog_fixed("RM-816")
def test_a_delete_over_an_id_range_reads_the_clustered_scan(rust_mongo: Any) -> None:
    db = _collection(rust_mongo)
    delete = {"q": {"_id": {"$gt": 1}}, "limit": 0}
    plan = db.command(
        {"explain": {"delete": "c", "deletes": [delete]}, "verbosity": "queryPlanner"}
    )["queryPlanner"]["winningPlan"]
    assert _leaf(plan)["stage"] == "CLUSTERED_IXSCAN"


@pytest.mark.backlog_fixed("RM-816")
def test_the_commands_answer_over_the_ids_of_a_clustered_collection(rust_mongo: Any) -> None:
    """mongod 8.2.11's answers; they were 0, [], None and errors."""
    db = _collection(rust_mongo)
    above = {"_id": {"$gt": 1}}

    def n(query: dict) -> Any:
        return mongo_answer(lambda: db.command({"count": "c", "query": query})["n"])

    assert [n({"_id": 3}), n(above), n({"_id": {"$in": [2, 4]}})] == [
        mongo_answer(lambda k=k: k) for k in (1, 4, 2)
    ]
    assert mongo_answer(lambda: db.c.distinct("_id")) == mongo_answer(lambda: [1, 2, 3, 4, 5])
    assert mongo_answer(lambda: db.c.distinct("x", {"_id": 3})) == mongo_answer(lambda: [3])
    assert db.c.find_one_and_update(above, {"$set": {"z": 1}}) == {"_id": 2, "x": 2}
    assert db.c.delete_many({"_id": {"$gt": 3}}).deleted_count == 2
    assert [d["_id"] for d in db.c.find()] == [1, 2, 3]


# `$or` of two `_id` ranges (mongod 8.2.11, 2026-11-26): SUBPLAN <- OR <-
# two CLUSTERED_IXSCANs, `[NaN, 2)` and `(8, Infinity]` for `$lt: 2` and
# `$gt: 8`; this server read it as one COLLSCAN under the SUBPLAN with the
# whole `$or` as its filter, because it plans no branch of an `$or` over the
# clustered key, until RM-817.


@pytest.mark.backlog_fixed("RM-817")
def test_an_or_of_id_ranges_is_an_or_of_clustered_scans(rust_mongo: Any) -> None:
    db = _collection(rust_mongo, range(1, 11))
    plan = db.c.find({"$or": [{"_id": {"$gt": 8}}, {"_id": {"$lt": 2}}]}).explain()
    win = plan["queryPlanner"]["winningPlan"]
    assert win["stage"] == "SUBPLAN"
    assert win["inputStage"]["stage"] == "OR"
    scans = win["inputStage"]["inputStages"]
    assert [(s["stage"], s["direction"], s["maxRecord"]) for s in scans] == [
        ("CLUSTERED_IXSCAN", "forward", 2),
        ("CLUSTERED_IXSCAN", "forward", float("inf")),
    ]


# Measured on mongod 8.2.11 (2026-11-29): a branch with `_id` bounds and
# another clause is a CLUSTERED_IXSCAN with the rest as its filter, and a
# branch naming no `_id` makes the whole `$or` one COLLSCAN. Before RM-817
# this server planned every such `$or` as the COLLSCAN.
@pytest.mark.backlog_fixed("RM-817")
def test_an_or_of_id_branches_reads_each_branch_as_mongod_does(rust_mongo: Any) -> None:
    db = _collection(rust_mongo, range(1, 11))
    db.c.update_many({}, [{"$set": {"y": {"$mod": ["$_id", 4]}}}])
    cases = [
        ({"$or": [{"_id": {"$gt": 8}}, {"_id": 2}]}, [2, 9, 10], 4, ["CLUSTERED_IXSCAN"] * 2),
        ({"$or": [{"_id": {"$gt": 8}}, {"y": 3}]}, [3, 7, 9, 10], 10, "COLLSCAN"),
        (
            {"$or": [{"_id": {"$gt": 8}, "y": 1}, {"_id": {"$lt": 3}}]},
            [1, 2, 9],
            5,
            ["CLUSTERED_IXSCAN"] * 2,
        ),
    ]
    for flt, ids, examined, stages in cases:
        assert sorted(d["_id"] for d in db.c.find(flt)) == ids
        e = db.command("explain", {"find": "c", "filter": flt}, verbosity="executionStats")
        assert e["executionStats"]["totalDocsExamined"] == examined, flt
        under = e["queryPlanner"]["winningPlan"]["inputStage"]
        got = (
            [s["stage"] for s in under["inputStages"]] if under["stage"] == "OR" else under["stage"]
        )
        assert got == stages, flt


# `min` / `max` with a hint of the clustered key set the scan's ends
# (mongod 8.2.11, 2026-11-29): `min` inclusive, `max` exclusive, tightened
# by the filter's own `_id` bounds (`{_id: {$gt: 3}}` with `min {_id: 2}`
# is `minRecord: 3`), and an end neither gives is left out of the plan.
# This server bounded the scan by the filter alone until RM-818.


@pytest.mark.backlog_fixed("RM-818")
def test_min_and_max_bound_the_clustered_scan(rust_mongo: Any) -> None:
    db = _collection(rust_mongo)
    cursor = db.c.find({"_id": {"$gt": 0}}).hint([("_id", 1)]).min([("_id", 2)]).max([("_id", 4)])
    plan = cursor.explain()["queryPlanner"]["winningPlan"]
    assert (plan["stage"], plan["minRecord"], plan["maxRecord"]) == ("CLUSTERED_IXSCAN", 2, 4)


@pytest.mark.backlog_fixed("RM-818")
def test_min_and_max_are_tightened_by_the_filter(rust_mongo: Any) -> None:
    db = _collection(rust_mongo)
    cases = [
        (
            db.c.find({"_id": {"$gt": 3}}).hint([("_id", 1)]).min([("_id", 2)]).max([("_id", 4)]),
            3,
            4,
        ),
        (db.c.find({"_id": {"$lt": 3}}).hint([("_id", 1)]).min([("_id", 2)]), 2, 3),
        (db.c.find({}).hint([("_id", 1)]).max([("_id", 4)]), None, 4),
        (db.c.find({}).hint([("_id", 1)]).min([("_id", 2)]), 2, None),
    ]
    got = []
    for cursor, _, _ in cases:
        plan = cursor.explain()["queryPlanner"]["winningPlan"]
        got.append((plan.get("minRecord"), plan.get("maxRecord")))
    assert got == [(lo, hi) for _, lo, hi in cases]


# The plan cache of a clustered collection (mongod 8.2.11, 2026-11-26): a
# `find` that mongod tries two plans for -- `{_id: {$gt: 1}, x: 1}` beside
# `x_1`, which wins -- leaves an entry in `$planCacheStats` that is active
# after the second run. A read of a clustered collection went through no
# trial here (`Storage::can_stream` was false for it), so it cached nothing
# until RM-819 streamed it.


@pytest.mark.backlog_fixed("RM-819")
def test_a_contested_read_of_a_clustered_collection_is_cached(rust_mongo: Any) -> None:
    db = _collection(rust_mongo, range(1, 11))
    db.c.create_index("x")
    for _ in range(3):
        list(db.c.find({"_id": {"$gt": 1}, "x": 3}))
    entries = list(db.c.aggregate([{"$planCacheStats": {}}]))
    assert [(e["createdFromQuery"]["query"], e["isActive"]) for e in entries] == [
        ({"_id": {"$gt": 1}, "x": 3}, True)
    ]


# The streamed CLUSTERED_IXSCAN seeks the near end and stops at the first
# document past the far one (mongod 8.2.11: `docsExamined` is the documents
# inside, plus that one), across the stream's batches and in both directions.
@pytest.mark.backlog_fixed("RM-819")
@pytest.mark.parametrize("direction", [1, -1])
def test_a_streamed_clustered_range_reads_the_documents_inside(
    rust_mongo: Any, direction: int
) -> None:
    db = _collection(rust_mongo, range(1, 1001))
    flt = {"_id": {"$gte": 100, "$lt": 700}}
    got = [d["_id"] for d in db.c.find(flt).sort("_id", direction).batch_size(50)]
    assert got == list(range(100, 700))[::direction]
    e = db.command(
        "explain",
        {"find": "c", "filter": flt, "sort": {"_id": direction}},
        verbosity="executionStats",
    )
    assert e["executionStats"]["totalDocsExamined"] == 601


# A `$group` the SBE runs over an `_id` range (mongod 8.2.11, 2026-11-26)
# is `GROUP <- CLUSTERED_IXSCAN` (minRecord 1, maxRecord Infinity, the
# filter empty) over a `scan` of the slot plan with `minRecordIdSlot` and
# `maxRecordIdSlot`, reading 4 of the 5 documents for `$gt: 1`; this server
# ran it as the `find`'s plan under a `$cursor` stage, `$group` apart.


@pytest.mark.backlog_fixed("RM-820")
def test_a_group_over_an_id_range_scans_the_clustered_range(rust_mongo: Any) -> None:
    db = _collection(rust_mongo)
    explained = db.command(
        {
            "explain": {
                "aggregate": "c",
                "pipeline": [
                    {"$match": {"_id": {"$gt": 1}}},
                    {"$group": {"_id": None, "n": {"$sum": 1}}},
                ],
                "cursor": {},
            },
            "verbosity": "executionStats",
        }
    )
    # The group runs in the SBE: its plan is the explain's own, not a
    # `$cursor` stage's.
    plan = explained.get("queryPlanner", {}).get("winningPlan", {})
    scan = plan.get("queryPlan", {}).get("inputStage", {})
    assert (scan.get("stage"), scan.get("minRecord"), scan.get("maxRecord")) == (
        "CLUSTERED_IXSCAN",
        1,
        float("inf"),
    )
    assert explained["executionStats"]["totalDocsExamined"] == 4


# The slot plan of a ranged group, as mongod 8.2.11 prints it (2026-11-29):
# the two RecordId constants take s1 and s2, the filter the range leaves
# reads its field with `getField` from the record (no scan field), and a
# lone `$skip`'s constant follows the record's slots.
_RANGED = [
    (
        [{"$match": {"_id": {"$gt": 1}, "x": 3}}],
        "$$RESULT=s9 env: { s1 = RecordId(2b02), s2 = RecordId(33ffffffffffffffff) }",
        '[2] project [s9 = newBsonObj("_id", s7, "n", s8)] \n'
        "[2] project [s7 = null, s8 = (convert ( s6, int32) ?: s6)] \n"
        "[2] group [] [s6 = count()] spillSlots[s5] mergingExprs[sum(s5)] \n"
        '[1] filter {traverseF(getField(s3, "x"), '
        "lambda(l2.0) { ((move(l2.0) == 3) ?: false) }, false)} \n"
        '[1] scan s3 s4 none none none none s1 s2 [] @"U" true false ',
        4,
        1,
    ),
    (
        [{"$match": {"_id": {"$gte": 2}}}, {"$skip": 1}],
        "$$RESULT=s10 env: { s1 = RecordId(2b04), s2 = RecordId(33ffffffffffffffff), s5 = 1 }",
        '[3] project [s10 = newBsonObj("_id", s8, "n", s9)] \n'
        "[3] project [s8 = null, s9 = (convert ( s7, int32) ?: s7)] \n"
        "[3] group [] [s7 = count()] spillSlots[s6] mergingExprs[sum(s6)] \n"
        "[2] limitskip none s5 \n"
        '[1] scan s3 s4 none none none none s1 s2 [] @"U" true false ',
        4,
        3,
    ),
]


@pytest.mark.backlog_fixed("RM-820")
@pytest.mark.parametrize(("front", "slots", "stages", "examined", "n"), _RANGED)
def test_a_ranged_group_prints_the_slot_plan_of_mongod(
    rust_mongo: Any, front: list, slots: str, stages: str, examined: int, n: int
) -> None:
    db = _collection(rust_mongo)
    pipeline = [*front, {"$group": {"_id": None, "n": {"$sum": 1}}}]
    explained = db.command(
        {
            "explain": {"aggregate": "c", "pipeline": pipeline, "cursor": {}},
            "verbosity": "executionStats",
        }
    )
    sbe = explained.get("queryPlanner", {}).get("winningPlan", {}).get("slotBasedPlan", {})
    assert (sbe.get("slots"), re.sub(r'@"[^"]*"', '@"U"', sbe.get("stages", ""))) == (slots, stages)
    assert explained["executionStats"]["totalDocsExamined"] == examined
    assert [d["n"] for d in db.c.aggregate(pipeline)] == [n]


# A hint names a clustered collection's key by the name it was created with
# (mongod 8.2.11, 2026-11-26: `clusteredIndex: {name: "ci"}` is hinted `"ci"`
# or `{_id: 1}`, and `"_id_"` is refused, BadValue "hint provided does not
# correspond to an existing index"). `explain` agreed since RM-739; a `find`
# resolved it in the store, which knew the `_id` index as `_id_` alone (RM-821).


@pytest.mark.backlog_fixed("RM-821")
def test_a_clustered_key_is_hinted_by_its_own_name(rust_mongo: Any) -> None:
    db = rust_mongo[f"cl_{uuid.uuid4().hex[:12]}"]
    db.create_collection("c", clusteredIndex={**_SPEC, "name": "ci"})
    db.c.insert_many([{"_id": i} for i in (3, 1, 2)])
    try:
        found: Any = [d["_id"] for d in db.c.find().hint("ci")]
    except Exception as err:  # noqa: BLE001 -- the refusal is the answer
        found = f"refused: {err}"
    assert found == [1, 2, 3]
    with pytest.raises(Exception, match="hint provided does not correspond"):
        list(db.c.find().hint("_id_"))


# `_id` against NaN (mongod 8.2.11, 2026-11-28, five `_id`s 1..5): NaN sorts
# below every number, so the bracket is NaN to Infinity. `{$gt: NaN}` and
# `{$gte: NaN}` are CLUSTERED_IXSCAN with `minRecord` NaN and `maxRecord`
# Infinity; `{$lt: NaN}` and `{$lte: NaN}` have `minRecord` and `maxRecord`
# NaN. This server (0.5.3-beta.199) explains `$gt` and `$lt` as COLLSCAN and
# bounds `$gte` to NaN..NaN (`$lte` is right, so it is not a case here).


def _nan_bounds(client: Any, op: str) -> Any:
    db = _collection(client)
    plan = db.c.find({"_id": {op: float("nan")}}).explain()["queryPlanner"]["winningPlan"]
    return [
        plan["stage"],
        *(repr(plan.get(k)) for k in ("direction", "minRecord", "maxRecord")),
    ]


@pytest.mark.backlog_fixed("RM-822")
@pytest.mark.parametrize("op", ["$gt", "$lt"])
def test_an_id_against_nan_is_a_bounded_clustered_scan(
    rust_mongo: Any, mongod: Any, op: str
) -> None:
    """`{_id: {$gt: NaN}}` and `$lt` were a plain COLLSCAN."""
    expected = _nan_bounds(mongod, op)
    assert expected[0] == "CLUSTERED_IXSCAN", expected
    assert _nan_bounds(rust_mongo, op) == expected


# A tailable cursor on a collection that is not capped (mongod 8.2.11,
# 2026-11-28): `find` and `explain` of a `find` are both refused, code 2
# (BadValue) "error processing query: ... tailable cursor requested on non
# capped collection", whatever the filter (`{_id: 3}`, `{}`, a range). This
# server refused the find the same way but explained an `_id` point as
# EXPRESS_CLUSTERED_IXSCAN, `{}` as a COLLSCAN and a range as a
# CLUSTERED_IXSCAN, until RM-823.


def _tailable(client: Any, flt: dict, explain: bool) -> tuple:
    db = client["rm823"]
    db.drop_collection("c")
    db.create_collection("c", clusteredIndex=_SPEC)
    db.c.insert_many([{"_id": i, "x": i} for i in range(1, 6)])
    cmd: dict = {"find": "c", "filter": flt, "tailable": True}
    if explain:
        cmd = {"explain": cmd, "verbosity": "queryPlanner"}
    answer = mongo_answer(lambda: db.command(cmd))
    return ("err", answer[1], answer[2]) if answer[0] == "err" else ("ok",)


@pytest.mark.backlog_fixed("RM-823")
@pytest.mark.parametrize("flt", [{"_id": 3}, {}, {"_id": {"$gt": 1}}])
def test_a_tailable_read_of_an_uncapped_clustered_collection_is_refused(
    rust_mongo: Any, mongod: Any, flt: dict
) -> None:
    expected = _tailable(mongod, flt, True)
    assert expected[:2] == ("err", 2), expected
    assert "tailable cursor requested on non capped collection" in expected[2]
    assert _tailable(rust_mongo, flt, True) == expected


@pytest.mark.backlog_fixed("RM-853")
def test_an_id_gte_nan_is_bounded_to_infinity(rust_mongo: Any, mongod: Any) -> None:
    """`{_id: {$gte: NaN}}` is bounded NaN..Infinity on mongod 8.2.11; this
    server (0.5.3-beta.199) bounded it NaN..NaN."""
    expected = _nan_bounds(mongod, "$gte")
    assert expected == ["CLUSTERED_IXSCAN", "'forward'", "nan", "inf"], expected
    assert _nan_bounds(rust_mongo, "$gte") == expected


@pytest.mark.backlog_fixed("RM-822")
@pytest.mark.parametrize(
    "flt",
    [
        {"_id": {"$gt": float("inf")}},
        {"_id": {"$lt": float("-inf")}},
        {"_id": {"$gt": 2, "$lt": float("nan")}},
        {"_id": {"$gt": Decimal128("NaN")}},
        {"_id": {"$lte": Decimal128("NaN")}},
        {"_id": {"$lt": Decimal128("Infinity")}},
    ],
)
def test_an_id_range_at_an_end_of_the_numbers_keeps_its_bounds(
    rust_mongo: Any, mongod: Any, flt: dict
) -> None:
    """An empty range is still a bounded scan, and where the operand meets
    the end of its type bracket the bracket's value is printed."""
    ours, theirs = _stage(rust_mongo, flt), _stage(mongod, flt)
    assert theirs["stage"] == "CLUSTERED_IXSCAN", theirs
    assert repr(ours) == repr(theirs)


_MIXED = [float("nan"), float("-inf"), 1, 2, 3, float("inf"), "a", "b", None, True, {"a": 1}]


@pytest.mark.backlog_fixed("RM-947")
@pytest.mark.parametrize("op", ["$gt", "$gte", "$lt", "$lte"])
@pytest.mark.parametrize("value", [2, float("nan"), "a", None, True])
def test_an_expr_range_on_a_clustered_id_holds_across_types(
    rust_mongo: Any, mongod: Any, op: str, value: Any
) -> None:
    """An `$expr` comparison holds across types, so its scan is open at the
    other end. It was bounded by the operand's type: `{$expr: {$gt:
    ["$_id", 2]}}` left out every string, document and boolean `_id`."""
    flt = {"$expr": {op: ["$_id", value]}}

    def answers(client: Any) -> tuple:
        db = _collection(client, _MIXED)
        plan = db.c.find(flt).explain()["queryPlanner"]["winningPlan"]
        bounds = {k: v for k, v in plan.items() if k in ("stage", "minRecord", "maxRecord")}
        found = [d["_id"] for d in db.c.find(flt)]
        back = [d["_id"] for d in db.c.find(flt).sort("_id", -1)]
        counted = db.c.count_documents(flt)
        deleted = db.c.delete_many(flt).deleted_count
        left = [d["_id"] for d in db.c.find().sort("_id", 1)]
        return bounds, found, back, counted, deleted, left

    expected = answers(mongod)
    assert expected[0]["stage"] == "CLUSTERED_IXSCAN", expected
    assert repr(answers(rust_mongo)) == repr(expected)


@pytest.mark.backlog_fixed("RM-948")
@pytest.mark.parametrize(
    "flt",
    [
        {"_id": {"$gt": float("nan")}},
        {"_id": {"$gte": float("nan")}},
        {"_id": {"$lt": 3}},
        {"_id": {"$gt": "a"}},
    ],
)
def test_a_read_returns_what_its_id_bounds_decide(rust_mongo: Any, mongod: Any, flt: dict) -> None:
    """mongod 8.2.11 does not recheck a comparison the scan's bounds decide,
    so it returns the numbers above NaN, a NaN below 3, and the `{}` that
    ends the string range. This server rechecked it and left them out, in
    `find`, `count`, `aggregate` and `delete` alike."""

    def answers(client: Any) -> str:
        db = _collection(client, _MIXED)
        found = [d["_id"] for d in db.c.find(flt)]
        counted = db.c.count_documents(flt)
        aggregated = [d["_id"] for d in db.c.aggregate([{"$match": flt}])]
        deleted = db.c.delete_many(flt).deleted_count
        left = [d["_id"] for d in db.c.find()]
        return repr((found, counted, aggregated, deleted, left))

    expected = answers(mongod)
    assert "[]" not in expected[:3]
    assert answers(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-949")
@pytest.mark.parametrize("value", [MinKey(), MaxKey()])
@pytest.mark.parametrize("op", ["$gt", "$gte", "$lt", "$lte"])
def test_an_id_against_min_key_or_max_key_is_bounded_by_it(
    rust_mongo: Any, mongod: Any, op: str, value: Any
) -> None:
    """mongod 8.2.11: both ends were the operand."""
    expected = _stage(mongod, {"_id": {op: value}})
    assert expected["minRecord"] == expected["maxRecord"] == value, expected
    assert _stage(rust_mongo, {"_id": {op: value}}) == expected
