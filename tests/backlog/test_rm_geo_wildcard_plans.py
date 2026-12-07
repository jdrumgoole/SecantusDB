"""Gap tests found closing RM-777 (2026-11-24): `$geoWithin` / `$geoIntersects`
and wildcard plans, measured against mongod 8.2.11 on the same documents.
"""

from __future__ import annotations

from typing import Any

import pymongo
import pytest

from tests.backlog.conftest import mongo_answer
from tests.backlog.test_rm_storage_model import _geo_wildcard_docs, _plan_collection

NEAR_PT = {"type": "Point", "coordinates": [5, 5]}


def _load(client: Any) -> Any:
    coll = client["gw777"]["p"]
    coll.drop()
    _plan_collection(coll)
    return coll


def _winning(coll: Any, flt: dict, verbosity: str = "queryPlanner", **kw: Any) -> dict:
    reply = coll.database.command(
        {"explain": {"find": coll.name, "filter": flt, **kw}, "verbosity": verbosity}
    )
    return reply


@pytest.mark.backlog_fixed("RM-779")
def test_a_near_with_a_range_on_the_leading_field_returns_every_match(
    mongod: Any, rust_mongo: Any
) -> None:
    """`{pts: {$near: ...}, t: {$gte: 2}}` over `{t: 1, pts: "2dsphere"}`
    returns the 30 documents with `t` of 2 or 3 on mongod 8.2.11;
    `secantusd-mdb` returned 28 (two `t: 3` documents were missing): the
    near search's scan left `t: 2` in the last interval of cells and began
    `t: 3` there, past the cells of the first. An equality on `t` and a
    range on the trailing field of a `2d` index returned them all. The
    same for each range, a `$geoNear` and a `$maxDistance`."""
    near = {"$geometry": NEAR_PT}
    reads = {
        "$gte 2": lambda c: c.find({"pts": {"$near": near}, "t": {"$gte": 2}}),
        "$gt 1": lambda c: c.find({"pts": {"$near": near}, "t": {"$gt": 1}}),
        "$lte 1": lambda c: c.find({"pts": {"$near": near}, "t": {"$lte": 1}}),
        "$gt 0 $lt 3": lambda c: c.find({"pts": {"$near": near}, "t": {"$gt": 0, "$lt": 3}}),
        "$nearSphere": lambda c: c.find({"pts": {"$nearSphere": near}, "t": {"$gte": 2}}),
        "$maxDistance": lambda c: c.find(
            {"pts": {"$near": {"$geometry": NEAR_PT, "$maxDistance": 5_000_000}}, "t": {"$gte": 2}}
        ),
        "$geoNear": lambda c: c.aggregate(
            [
                {
                    "$geoNear": {
                        "near": NEAR_PT,
                        "key": "pts",
                        "spherical": True,
                        "distanceField": "d",
                        "query": {"t": {"$gte": 2}},
                    }
                }
            ]
        ),
    }
    ref, got = _load(mongod), _load(rust_mongo)
    for label, read in reads.items():
        assert sorted(d["_id"] for d in read(got)) == sorted(d["_id"] for d in read(ref)), label


@pytest.mark.backlog_fixed("RM-779")
def test_a_near_over_a_multikey_trailing_field_bounds_it_by_one_predicate(
    mongod: Any, rust_mongo: Any
) -> None:
    """Two predicates on a multikey field may be met by different elements
    of an array, so mongod bounds it by ONE (`t: {$gte: 1, $lte: 2}` scans
    `[-inf, 2]`, and a document holding `[3, 0]` is returned). The near
    search intersected them, and a `2d` or `2dsphere` `$near` and a
    `$geoNear` returned 45 of 60 documents (0 of 30 for `$gt: 0, $lt: 1`)."""

    def arrays(coll: Any) -> Any:
        coll.drop()
        docs = _geo_wildcard_docs()
        for d in docs:
            d["t"] = [d["t"], (d["t"] + 1) % 4]
        coll.insert_many(docs)
        coll.create_index([("flat", "2d"), ("t", 1)], name="flat_t")
        coll.create_index([("t", 1), ("pts", "2dsphere")], name="t_pts")
        return coll

    sphere = {"$geometry": NEAR_PT}
    reads = {}
    for label, rng in {
        "$gte $lte": {"$gte": 1, "$lte": 2},
        "$gt $lt": {"$gt": 0, "$lt": 1},
        "$gte $lt": {"$gte": 3, "$lt": 1},
    }.items():
        reads[f"2dsphere {label}"] = lambda c, rng=rng: c.find({"pts": {"$near": sphere}, "t": rng})
        reads[f"2d {label}"] = lambda c, rng=rng: c.find({"flat": {"$near": [3, 4]}, "t": rng})
        reads[f"$geoNear {label}"] = lambda c, rng=rng: c.aggregate(
            [
                {
                    "$geoNear": {
                        "near": [3, 4],
                        "key": "flat",
                        "distanceField": "d",
                        "query": {"t": rng},
                    }
                }
            ]
        )
    ref = arrays(mongod["gw779"]["m"])
    got = arrays(rust_mongo["gw779"]["m"])
    for label, read in reads.items():
        assert sorted(d["_id"] for d in read(got)) == sorted(d["_id"] for d in read(ref)), label


@pytest.mark.backlog_fixed("RM-783")
def test_a_near_over_a_compound_2dsphere_index_without_a_single_interval_is_refused(
    mongod: Any, rust_mongo: Any
) -> None:
    """Over `{t: 1, pts: "2dsphere"}` mongod 8.2.11 refuses (291,
    NoQueryExecutionPlans) a `$near` that no predicate bounds the LEADING
    field `t` of: "unable to find index for $geoNear query" when `t` has no
    usable predicate, "No query solutions" when only a negation, an `$or`
    or the like touches it; it answers `$exists`, `$in`, `$type`, a range
    and a hint. A compound `2d` index answers all of these."""
    queries = [
        {},
        {"z": 3},
        {"t": {"$ne": 2}},
        {"t": {"$nin": [1, 2]}},
        {"t": {"$not": {"$gt": 1}}},
        {"t": {"$exists": False}},
        {"t": {"$size": 1}},
        {"$or": [{"t": 1}, {"t": {"$gt": 5}}]},
        {"z": 3, "t": {"$ne": 2}},
        {"t": 2},
        {"t": {"$gt": 1}},
        {"t": {"$in": [1, 2]}},
        {"t": {"$in": []}},
        {"t": {"$exists": True}},
        {"t": {"$type": "int"}},
        {"t": {"$ne": 1, "$gt": 0}},
    ]
    near = {"pts": {"$near": {"$geometry": NEAR_PT}}}

    def read(coll: Any, q: dict) -> list:
        flt = {**near, **q}
        out: list = []
        for fn in (
            lambda: len(list(coll.find(flt))),
            lambda: len(list(coll.find(flt, {"z": 1}).sort("z", 1).limit(3).skip(1))),
            lambda: coll.database.command("count", coll.name, query=flt)["n"],
            lambda: coll.database.command(
                {"explain": {"find": coll.name, "filter": flt}, "verbosity": "queryPlanner"}
            )["queryPlanner"]["winningPlan"]["stage"],
            lambda: coll.database.command("distinct", coll.name, key="z", query=flt)["values"],
            lambda: coll.update_many(flt, {"$set": {"u": 1}}).matched_count,
            lambda: len(
                list(
                    coll.aggregate(
                        [
                            {
                                "$geoNear": {
                                    "near": NEAR_PT,
                                    "key": "pts",
                                    "spherical": True,
                                    "distanceField": "d",
                                    "query": q,
                                }
                            }
                        ]
                    )
                )
            ),
            lambda: len(list(coll.find(flt).hint("t_pts"))),
        ):
            got = mongo_answer(fn)
            out.append(
                (got[0], got[1] if got[0] == "err" else None, got[2:] if got[0] == "err" else None)
            )
        return out

    answers = []
    for client in (mongod, rust_mongo):
        coll = _load(client)
        answers.append([read(coll, q) for q in queries])
    assert answers[1] == answers[0]
    # A `2d` index answers each of them.
    for client in (mongod, rust_mongo):
        coll = _load(client)
        for q in queries:
            got = mongo_answer(
                lambda q=q, coll=coll: list(coll.find({"flat": {"$near": [3, 4]}, **q}))
            )
            assert got[0] == "ok", (q, got)


@pytest.mark.backlog_fixed("RM-780")
def test_a_near_stage_reports_its_inner_scans_and_counts_their_keys(
    mongod: Any, rust_mongo: Any
) -> None:
    """mongod's `executionStats` for `{flat: {$near: [3, 4]}, t: 1}` list
    in the winning plan the GEO_NEAR_2D stage's `inputStages` (one FETCH
    over IXSCAN per ring it searched) and examine 87 keys; `secantusd-mdb`
    listed none and examined 79: its density estimate scanned the centre's
    neighbouring cells unsorted, missed the entry at level 7 and began
    with a ring twice mongod's."""
    flt = {"flat": {"$near": [3, 4]}, "t": 1}
    answers = []
    for client in (mongod, rust_mongo):
        reply = _winning(_load(client), flt, "executionStats")
        plan = reply["queryPlanner"]["winningPlan"]
        answers.append(
            (
                plan["stage"],
                len(plan.get("inputStages", [])),
                reply["executionStats"]["totalKeysExamined"],
            )
        )
    assert answers[1] == answers[0]


@pytest.mark.backlog_fixed("RM-780")
def test_an_executed_flat_near_plan_lists_each_rings_scan_as_mongod_does(
    mongod: Any, rust_mongo: Any
) -> None:
    """mongod 8.2.11's executed `winningPlan` of a `$near` over `{flat:
    "2d", t: 1}` lists every ring's FETCH over IXSCAN without counts, the
    predicates on `t` as each IXSCAN's `filter`; the `queryPlanner`
    verbosity lists none. Each plan, whole, is mongod's."""
    queries = [
        {"flat": {"$near": [3, 4]}},
        {"flat": {"$near": [3, 4]}, "t": 1},
        {"flat": {"$near": [3, 4]}, "t": {"$gt": 0, "$lt": 3}},
        {"flat": {"$near": [3, 4]}, "t": {"$gt": 0}, "z": 1},
    ]
    answers = []
    for client in (mongod, rust_mongo):
        coll = _load(client)
        answers.append(
            [
                _winning(coll, q, v)["queryPlanner"]["winningPlan"]
                for q in queries
                for v in ("queryPlanner", "executionStats")
            ]
        )
    assert answers[1] == answers[0]


@pytest.mark.backlog_fixed("RM-857")
def test_a_sphere_near_rings_scan_lists_the_other_fields_bounds(
    mongod: Any, rust_mongo: Any
) -> None:
    """mongod 8.2.11's ring IXSCANs under a GEO_NEAR_2DSPHERE over `{t: 1,
    pts: "2dsphere"}` for `{pts: {$near: ...}, t: 2}` list `t`'s bounds as
    `["[2, 2]"]`; `secantusd-mdb` listed `["[MinKey, MaxKey]"]` (its scans
    were bounded; only the rendering was wrong)."""
    flt = {"pts": {"$near": {"$geometry": NEAR_PT}}, "t": 2}
    answers = []
    for client in (mongod, rust_mongo):
        stages = _winning(_load(client), flt, "executionStats")["executionStats"]
        near = stages["executionStages"]
        while near["stage"] != "GEO_NEAR_2DSPHERE":
            near = near["inputStage"]
        answers.append([r["inputStage"]["indexBounds"]["t"] for r in near["inputStages"]])
    assert answers[1] == answers[0]


def _near_stage(reply: dict) -> dict:
    stage = reply["executionStats"]["executionStages"]
    while not stage["stage"].startswith("GEO_NEAR") and "inputStage" in stage:
        stage = stage["inputStage"]
    return stage


@pytest.mark.backlog_fixed("RM-857")
def test_a_sphere_near_rings_scan_prints_each_kind_of_bound(mongod: Any, rust_mongo: Any) -> None:
    """Each ring's IXSCAN lists the bounds of every field but the geo one as
    mongod 8.2.11 does: a point in the query's own type, ranges, several
    intervals, high to low under a descending field (one no predicate bounds
    included), and those of one predicate when the field is multikey."""
    indexes = [
        [("t", 1), ("pts", "2dsphere")],
        [("t", -1), ("pts", "2dsphere")],
        [("pts", "2dsphere"), ("t", -1)],
        [("t", 1), ("pts", "2dsphere"), ("z", -1)],
    ]
    preds: list = [2, 2.0, {"$gte": 1, "$lt": 3}, {"$gt": 1}, {"$in": [1, 3]}, {"$exists": True}]

    def read(client: Any, index: list, arrays: bool) -> list:
        coll = client["gw857"]["b"]
        coll.drop()
        docs = _geo_wildcard_docs()
        if arrays:
            for d in docs:
                d["t"] = [d["t"], (d["t"] + 1) % 4]
        coll.insert_many(docs)
        coll.create_index(index, name="i")
        out = []
        for pred in preds:
            flt = {"pts": {"$near": {"$geometry": NEAR_PT}}, "t": pred}
            reply = _winning(coll, flt, "executionStats")
            rings = _near_stage(reply).get("inputStages", [])
            assert rings, (index, pred)
            for ring in rings:
                bounds = dict(ring["inputStage"]["indexBounds"])
                bounds.pop("pts")
                out.append((str(pred), bounds))
        return out

    for index in indexes:
        for arrays in (False, True):
            # Every ring of a search has the same bounds on these fields.
            ref, got = (
                [x for i, x in enumerate(rows) if x not in rows[:i]]
                for rows in (read(mongod, index, arrays), read(rust_mongo, index, arrays))
            )
            assert got == ref, (index, arrays)


@pytest.mark.backlog_fixed("RM-1058")
def test_a_near_of_one_ring_lists_it_as_its_input_stage(mongod: Any, rust_mongo: Any) -> None:
    """mongod 8.2.11 prints a stage's only child as `inputStage`, so a
    `$near` whose search took one ring has no `inputStages`, in its
    execution stages or its executed plan; `secantusd-mdb` listed an array
    of one. Both replies' stages, whole."""
    flt = {"pts": {"$near": {"$geometry": NEAR_PT}}, "t": "a"}
    answers = []
    for client in (mongod, rust_mongo):
        reply = _winning(_load(client), flt, "executionStats")
        near = _near_stage(reply)
        plan = reply["queryPlanner"]["winningPlan"]
        answers.append((near.get("inputStage"), "inputStages" in near, plan))
    assert answers[0][0] is not None
    for stage in (a[0] for a in answers if a[0]):
        for s in (stage, stage["inputStage"]):
            s.pop("executionTimeMillisEstimate")
    assert answers[1] == answers[0]


@pytest.mark.backlog_fixed("RM-1056")
def test_a_sphere_nears_explain_applies_every_predicate_it_absorbs(
    mongod: Any, rust_mongo: Any
) -> None:
    """mongod 8.2.11's explain of a `$near` over `{t: 1, pts: "2dsphere"}`
    reports 30, 15, 30 and 0 documents for these predicates on `t`;
    `secantusd-mdb` reported all 60 (a find returned the right ones): its
    search read its bounds from the query, declined these, and dropped the
    predicates the plan had absorbed. It now scans the planner's bounds."""
    preds: list = [
        {"t": {"$ne": 1, "$gt": 0}},
        {"t": {"$eq": 2, "$gt": 1}},
        {"$and": [{"t": {"$gt": 0}}, {"t": {"$lt": 3}}]},
        {"t": {"$eq": {"a": 1}}},
    ]
    answers = []
    for client in (mongod, rust_mongo):
        coll = _load(client)
        answers.append(
            [
                _winning(coll, {"pts": {"$near": {"$geometry": NEAR_PT}}, **p}, "executionStats")[
                    "executionStats"
                ]["nReturned"]
                for p in preds
            ]
        )
    assert answers[1] == answers[0]


def _ring_scans(client: Any, index: list, pred: Any) -> list:
    """Each ring's IXSCAN `(keysExamined, seeks)` for `{pts: {$near: ...},
    t: pred}` over `index`."""
    coll = client["gw1057"]["p"]
    coll.drop()
    coll.insert_many(_geo_wildcard_docs())
    coll.create_index(index)
    flt = {"pts": {"$near": {"$geometry": NEAR_PT}}, "t": pred}
    near = _near_stage(_winning(coll, flt, "executionStats"))
    return [
        (r["inputStage"]["keysExamined"], r["inputStage"]["seeks"]) for r in near["inputStages"]
    ]


@pytest.mark.backlog_fixed("RM-1057")
def test_a_sphere_near_after_an_equality_examines_mongods_keys(
    mongod: Any, rust_mongo: Any
) -> None:
    """mongod 8.2.11's rings for `{pts: {$near: ...}, t: 2}` over `{t: 1,
    pts: "2dsphere"}` examine 20, 23, 5, 2 and 0 keys; `secantusd-mdb`'s
    were 21, 23, 5, 2 and 1. A scan whose earlier fields were all at the
    end of their last interval read one key past them, where mongod stops;
    a ring of one interval read the key past its end, where mongod's
    cursor has an end position; and the scan ignored a descending field's
    direction (`{$gt: 1}` over `{t: -1, pts: "2dsphere"}`: one key fewer
    a ring)."""
    indexes = [
        [("t", 1), ("pts", "2dsphere")],
        [("t", -1), ("pts", "2dsphere")],
        [("pts", "2dsphere"), ("t", 1)],
        [("pts", "2dsphere"), ("t", -1)],
        [("t", 1), ("pts", "2dsphere"), ("z", -1)],
    ]
    preds: list = [2, {"$gt": 1}, {"$gte": 1, "$lte": 2}, {"$in": [1, 3]}]
    answers = [
        [[_ring_scans(client, index, p) for p in preds] for index in indexes]
        for client in (mongod, rust_mongo)
    ]
    assert answers[1] == answers[0]


@pytest.mark.backlog_fixed("RM-1084")
def test_a_sphere_near_with_low_values_of_the_other_field_has_mongods_rings(
    mongod: Any, rust_mongo: Any
) -> None:
    """For `{pts: {$near: ...}, t: {$lte: 1}}` over `{t: 1, pts:
    "2dsphere"}` mongod 8.2.11 searches six rings (keys examined 16, 52,
    31, 7, 3, 3); `secantusd-mdb` searched five (46, 42, 10, 3, 3), as for
    `{$lt: 3}`, `{$in: [0, 2]}`, a descending `t`, and `t` after the geo
    field. Its density estimator scanned the centre's four neighbour cells
    in their unsorted order, so a scan past one interval skipped the
    entries of an earlier one and the estimate came out coarser."""
    preds: list = [{"$lte": 1}, {"$lt": 3}, {"$in": [0, 2]}]
    indexes = [[("t", 1), ("pts", "2dsphere")], [("pts", "2dsphere"), ("t", -1)]]
    answers = [
        [[_ring_scans(client, index, p) for p in preds] for index in indexes]
        for client in (mongod, rust_mongo)
    ]
    assert answers[1] == answers[0]


@pytest.mark.backlog_fixed("RM-781")
def test_a_hint_to_a_wildcard_index_no_predicate_can_use_is_refused(
    mongod: Any, rust_mongo: Any
) -> None:
    """mongod 8.2.11 refuses (NoQueryExecutionPlans, 291) a hint to a
    wildcard index when no predicate of the query bounds a path it keys,
    since it will not build a whole-index scan of one: "$hint: refusing to
    build whole-index solution, because it's a wildcard index" when the
    query names one path the index expands to, "No query solutions" when it
    names none or several. `{"w.a": {$ne: 3}}` and a `$geoWithin` hinted to
    `$**` are the first. A query that bounds a path is planned."""
    queries = [
        {"w.a": {"$ne": 3}},
        {"poly": {"$geoWithin": {"$geometry": NEAR_PT_POLY}}},
        {},
        {"_id": 5},
        {"z": {"$ne": 3}, "w.a": {"$ne": 3}},
        {"$or": [{"w.a": {"$ne": 1}}, {"z": 2}]},
        {"$or": [{"w.a": 1}, {"z": 2}]},
        {"w.a": {"$size": 1}},
        {"w.a": None},
        {"w.a": 3},
        {"w.a": {"$gt": 1, "$ne": 2}},
        {"z": {"$mod": [2, 0]}},
        {"w.a": {"$in": []}},
        {"$expr": {"$eq": ["$z", 3]}},
    ]
    hints = ["all_w", "w_w", "proj_w", "excl_w", "part_w"]

    def read(coll: Any, flt: dict, hint: str) -> list:
        out: list = []
        for fn in (
            lambda: len(list(coll.find(flt).hint(hint))),
            lambda: len(list(coll.find(flt, {"z": 1}).hint(hint).sort("z", 1).limit(3).skip(1))),
            lambda: coll.database.command("count", coll.name, query=flt, hint=hint)["n"],
            lambda: coll.database.command(
                {
                    "explain": {"find": coll.name, "filter": flt, "hint": hint},
                    "verbosity": "queryPlanner",
                }
            )["queryPlanner"]["winningPlan"]["stage"],
            lambda: len(list(coll.aggregate([{"$match": flt}], hint=hint))),
            lambda: coll.database.command(
                "update", coll.name, updates=[{"q": flt, "u": {"$set": {"u": 1}}, "hint": hint}]
            ).get("writeErrors"),
        ):
            got = mongo_answer(fn)
            out.append(got if got[0] == "err" else got[:1] + (None,))
        return out

    answers = []
    for client in (mongod, rust_mongo):
        coll = _load(client)
        answers.append([[read(coll, q, h) for h in hints] for q in queries])
    assert answers[1] == answers[0]


@pytest.mark.backlog_fixed("RM-785")
def test_a_hinted_near_over_an_unbounded_leading_field_scans_the_whole_index(
    mongod: Any, rust_mongo: Any
) -> None:
    """Hinted to `{t: 1, pts: "2dsphere"}` with no usable predicate on `t`,
    mongod 8.2.11 plans a FETCH over a whole-index IXSCAN (bounds
    `[MinKey, MaxKey]` on both fields) with the `$near` as the fetch's
    filter, and returns the documents in the index's key order; for `{z: 3}`
    `[12, 48, 21, 57, 30, 3, 39]`. `secantusd-mdb` returned them nearest
    first, and planned GEO_NEAR_2DSPHERE for `t: {$ne: 2}`."""
    near = {"pts": {"$near": {"$geometry": NEAR_PT}}}
    answers = []
    for client in (mongod, rust_mongo):
        coll = _load(client)
        one = []
        for q in ({"z": 3}, {"t": {"$ne": 2}}, {}):
            ids = [d["_id"] for d in coll.find({**near, **q}).hint("t_pts")]
            stage = _winning(coll, {**near, **q}, hint="t_pts")["queryPlanner"]["winningPlan"]
            one.append((ids, stage["stage"]))
        answers.append(one)
    assert answers[1] == answers[0]


@pytest.mark.backlog_fixed("RM-786")
def test_a_hinted_geo_near_stage_over_an_unbounded_leading_field_fails_in_the_executor(
    mongod: Any, rust_mongo: Any
) -> None:
    """An `aggregate` `$geoNear` hinted to `t_pts` with a `query` that bounds
    no leading field (`{z: 3}`, `{t: {$ne: 2}}`) fails on mongod 8.2.11 with
    9911902, "Query returned a document that is unexpectedly missing the
    geoNear distance: {...}": the hint's whole-index scan returns documents
    the stage never measured. `secantusd-mdb` answered the documents."""
    answers = []
    for client in (mongod, rust_mongo):
        coll = _load(client)
        one = []
        for q in ({"z": 3}, {"t": {"$ne": 2}}, {"t": 2}):
            got = mongo_answer(
                lambda q=q, coll=coll: list(
                    coll.aggregate(
                        [
                            {
                                "$geoNear": {
                                    "near": NEAR_PT,
                                    "key": "pts",
                                    "spherical": True,
                                    "distanceField": "d",
                                    "query": q,
                                }
                            }
                        ],
                        hint="t_pts",
                    )
                )
            )
            one.append((got[0], got[1] if got[0] == "err" else None))
        answers.append(one)
    assert answers[1] == answers[0]


@pytest.mark.backlog_fixed("RM-787")
def test_an_explain_of_a_geo_near_stage_is_the_geo_near_cursor_with_its_query(
    mongod: Any, rust_mongo: Any
) -> None:
    """mongod 8.2.11's `explain` of `aggregate` with a leading `$geoNear`
    over `{t: 1, pts: "2dsphere"}` lists a `$geoNearCursor` stage whose
    `parsedQuery` is the `query` and the near leaf
    (`{$and: [{t: {$eq: 2}}, {pts: {$nearSphere: ...}}]}`) over a
    GEO_NEAR_2DSPHERE winning plan, and the stages after it as the
    pipeline's; `secantusd-mdb` listed a `$cursor` with an empty
    `parsedQuery` over a COLLSCAN. `$near` when not spherical, the
    distances as doubles beside the point, a legacy point as given."""
    specs = [
        {"query": {"t": 2}, "spherical": True},
        {"query": {"t": {"$gt": 1}}},
        {"query": {"t": 2}, "spherical": True, "maxDistance": 1000, "minDistance": 5},
        {"query": {"t": 2, "z": 3}, "spherical": True},
        {"query": {"t": 2}, "spherical": True, "near": [5, 5]},
    ]
    answers = []
    for client in (mongod, rust_mongo):
        coll = _load(client)
        one = []
        for extra in specs:
            spec = {"near": NEAR_PT, "key": "pts", "distanceField": "d", **extra}
            for verbosity in ("queryPlanner", "executionStats"):
                reply = coll.database.command(
                    {
                        "explain": {
                            "aggregate": coll.name,
                            "pipeline": [{"$geoNear": spec}, {"$limit": 3}],
                            "cursor": {},
                        },
                        "verbosity": verbosity,
                    }
                )
                stage = reply["stages"][0]
                name = next(iter(stage))
                planner = stage[name]["queryPlanner"]
                one.append(
                    (
                        name,
                        planner["parsedQuery"],
                        planner["winningPlan"]["stage"],
                        [next(iter(s)) for s in reply["stages"][1:]],
                    )
                )
        answers.append(one)
    assert answers[1] == answers[0]


@pytest.mark.backlog_fixed("RM-847")
def test_a_near_sphere_on_a_bare_geojson_point_is_a_near_query(
    mongod: Any, rust_mongo: Any
) -> None:
    """mongod 8.2.11 reads `{pts: {$nearSphere: {type: "Point",
    coordinates: [5, 5]}}}` (a GeoJSON point with no `$geometry`) as a
    near query and plans it as GEO_NEAR_2DSPHERE over `{t: 1, pts:
    "2dsphere"}`, listing the leaf as given; `secantusd-mdb` refused it
    with 2, "invalid argument in geo near query: 0"."""
    flt = {"t": 2, "pts": {"$nearSphere": NEAR_PT}}

    def answer(coll: Any) -> tuple:
        def planned() -> tuple:
            r = coll.database.command(
                {"explain": {"find": coll.name, "filter": flt}, "verbosity": "queryPlanner"}
            )
            qp = r["queryPlanner"]
            return (qp["parsedQuery"], qp["winningPlan"]["stage"])

        def found() -> int:
            return len(list(coll.find(flt)))

        return (mongo_answer(planned), mongo_answer(found))

    answers = [answer(_load(client)) for client in (mongod, rust_mongo)]
    assert answers[1] == answers[0]


def _near_answers(client: Any, name: str, kind: str, conds: list[dict], ask: Any) -> list:
    """What `ask(coll, {"p": cond})` answers for each of `conds`, over a
    grid of points in a fresh collection with a `kind` index."""
    coll = client["near_operands"][name]
    coll.drop()
    coll.insert_many([{"_id": i, "p": [i % 7, i // 7]} for i in range(49)])
    coll.create_index([("p", kind)])
    return [(c, mongo_answer(lambda c=c: ask(coll, {"p": c}))) for c in conds]


def _ids(coll: Any, flt: dict) -> list:
    return sorted(d["_id"] for d in coll.find(flt))


def _keyed_plan(coll: Any, flt: dict) -> tuple:
    reply = coll.database.command(
        {"explain": {"find": coll.name, "filter": flt}, "verbosity": "queryPlanner"}
    )
    planner = reply["queryPlanner"]
    return (
        planner["parsedQuery"],
        planner["winningPlan"]["stage"],
        planner["planCacheShapeHash"],
    )


@pytest.mark.backlog_fixed("RM-1033")
@pytest.mark.parametrize("op", ["$near", "$nearSphere", "$geoNear"])
def test_a_near_operand_is_refused_as_mongod_refuses_it(
    mongod: Any, rust_mongo: Any, op: str
) -> None:
    """mongod 8.2.11 reads a near operand as a point (legacy or GeoJSON)
    and, when it is neither, as `{$geometry: ...}`, naming the first
    argument it does not know. `secantusd-mdb` named another one, gave a
    negative `$minDistance` 16898 (mongod: 16894) and a non-number 16897
    (16893), and took a negative third number and a legacy `$geometry`."""
    crs = {"type": "name", "properties": {"name": "urn:x-mongodb:crs:strictwinding:EPSG:4326"}}
    operands: list[Any] = [
        {"type": "Point"},
        {"type": "LineString", "coordinates": [[0, 0], [1, 1]]},
        {"coordinates": [5, 5], "type": 1},
        {"type": "Point", "coordinates": [200, 5]},
        dict(NEAR_PT, crs=crs),
        {"x": "a"},
        [5, 5, -1],
        [5, 5, "x"],
        {"$maxDistance": 3},
        {"$geometry": 5},
        {"$geometry": [5, 5]},
        {"$geometry": ["a", 5]},
        {"$geometry": {"x": 5, "y": 5}},
    ]
    conds = [{op: o} for o in operands]
    for point in (NEAR_PT, {"type": "Point"}):
        conds += [
            {op: point, "$maxDistance": 300000},
            {op: point, "$minDistance": 300000, "$maxDistance": 600000},
            {op: point, "$minDistance": -1},
            {op: point, "$minDistance": "a"},
            {op: point, "$maxDistance": -1},
            {op: point, "$foo": 1},
        ]
    answers = [_near_answers(c, "refused", "2dsphere", conds, _ids) for c in (mongod, rust_mongo)]
    assert answers[1] == answers[0]


@pytest.mark.backlog_fixed("RM-1034")
def test_geo_near_and_its_distances_are_planned_and_keyed_as_near(
    mongod: Any, rust_mongo: Any
) -> None:
    """mongod 8.2.11 plans the `$geoNear` query operator as it plans
    `$near` (`secantusd-mdb` explained a COLLSCAN and split its distances
    off), leaves a near query's distances out of its plan cache key (which
    had none), and keys a `$nearSphere` of a `$geometry` as a `$near`."""
    geometry = {"$geometry": NEAR_PT}
    sphere = [
        {"$geoNear": NEAR_PT},
        {"$geoNear": NEAR_PT, "$maxDistance": 300000},
        {"$geoNear": geometry},
        {"$near": NEAR_PT, "$maxDistance": 300000},
        {"$near": {"coordinates": [5, 5]}},
        {"$near": {"$maxDistance": 3, "$geometry": NEAR_PT}},
        {"$nearSphere": NEAR_PT, "$minDistance": 5, "$maxDistance": 300000},
        {"$nearSphere": geometry},
        {"$near": [5, 5, 0.05]},
        {"$geoNear": [5, 5], "$maxDistance": 3},
    ]
    flat = [
        {"$geoNear": [5, 5]},
        {"$geoNear": [5, 5], "$maxDistance": 3},
        {"$near": [5, 5], "$maxDistance": 3},
        {"$near": NEAR_PT},
    ]
    answers = [
        [
            _near_answers(c, "planned", "2dsphere", sphere, _keyed_plan),
            _near_answers(c, "planned", "2d", flat, _keyed_plan),
        ]
        for c in (mongod, rust_mongo)
    ]
    assert answers[1] == answers[0]


@pytest.mark.backlog_fixed("RM-1035")
def test_a_bare_geojson_near_has_mongods_query_shape_hash(mongod: Any, rust_mongo: Any) -> None:
    """mongod 8.2.11's explain gives a near query on a bare GeoJSON point a
    `queryShapeHash`; `secantusd-mdb` gave none."""

    def shape(coll: Any, flt: dict) -> Any:
        return coll.database.command(
            {"explain": {"find": coll.name, "filter": flt}, "verbosity": "queryPlanner"}
        ).get("queryShapeHash")

    reversed_pt = {"coordinates": [5, 5], "type": "Point"}
    conds = [
        {"$near": NEAR_PT},
        {"$near": reversed_pt},
        {"$nearSphere": NEAR_PT, "$maxDistance": 5},
        {"$geoNear": NEAR_PT, "$maxDistance": 5},
        {"$near": NEAR_PT, "$uniqueDocs": True},
        {"$near": {"$geometry": {"coordinates": [5, 5]}}},
        {"$near": {**NEAR_PT, "$minDistance": 1}},
    ]
    legacy = [
        {"$near": [5, 5, 2]},
        {"$near": [5, 5], "$uniqueDocs": True},
        {"$near": {"x": 5, "y": 5, "d": 2}},
        {"$geoNear": [5, 5]},
    ]
    answers = [
        [
            _near_answers(c, "shape", "2dsphere", conds, shape),
            _near_answers(c, "shape_2d", "2d", legacy, shape),
        ]
        for c in (mongod, rust_mongo)
    ]
    assert answers[1] == answers[0]


@pytest.mark.backlog_fixed("RM-1036")
def test_a_malformed_near_is_refused_in_mongods_order(mongod: Any, rust_mongo: Any) -> None:
    """mongod 8.2.11 refuses a near operator in a `$match` (5626500) before
    it reads the operand, and a `$maxDistance` ahead of a `$near` as an
    unknown operator; `secantusd-mdb` answered 2 for the operand, and "near
    must be first in: ..."."""

    def matched(coll: Any, flt: dict) -> list:
        return list(coll.aggregate([{"$match": flt}]))

    first = [{"$maxDistance": 1, "$near": NEAR_PT}]
    answers = [
        [
            _near_answers(c, "order", "2dsphere", [{"$near": {"type": "Point"}}], matched),
            _near_answers(c, "order", "2dsphere", first, _ids),
        ]
        for c in (mongod, rust_mongo)
    ]
    assert answers[1] == answers[0]


NEAR_PT_POLY = {
    "type": "Polygon",
    "coordinates": [[[0, 0], [19, 0], [19, 19], [0, 19], [0, 0]]],
}

assert pymongo  # the fixtures need it


@pytest.mark.backlog_fixed("RM-1092")
def test_a_sphere_nears_explain_filters_an_inexact_predicate(mongod: Any, rust_mongo: Any) -> None:
    """mongod 8.2.11's explain of `{pts: {$near: ...}, t: {$mod: [2, 0]}}`
    over `{t: 1, pts: "2dsphere"}` returns 30 documents, the `$mod` left on
    the FETCH above GEO_NEAR_2DSPHERE; `secantusd-mdb` absorbed it into the
    near stage with no filter and returned 60."""
    flt = {"pts": {"$near": {"$geometry": NEAR_PT}}, "t": {"$mod": [2, 0]}}
    answers = [
        _winning(_load(client), flt, "executionStats")["executionStats"]["nReturned"]
        for client in (mongod, rust_mongo)
    ]
    assert answers[1] == answers[0]
