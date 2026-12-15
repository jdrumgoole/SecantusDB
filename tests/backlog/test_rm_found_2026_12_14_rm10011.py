"""Found 2026-12-14 working RM-10011 and RM-10012 (the stages `$scoreFusion`
and `$rankFusion` desugar into), compared with a live mongod 8.2.11."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer

RANK = {
    "$rankFusion": {
        "input": {"pipelines": {"a": [{"$sort": {"x": 1}}], "b": [{"$sort": {"x": -1}}]}}
    }
}
SCORE_FUSION = {
    "$scoreFusion": {
        "input": {
            "pipelines": {"a": [{"$score": {"score": "$x"}}]},
            "normalization": "none",
        }
    }
}
SCORE = {"$score": {"score": "$x"}}
FUSIONS = {"rank": RANK, "score_fusion": SCORE_FUSION, "score": SCORE}


def _db(client: Any, name: str) -> Any:
    client.drop_database(name)
    db = client[name]
    db.d.insert_many([{"_id": i, "x": i, "s": f"w{i}"} for i in range(1, 7)])
    return db


def _ids(db: Any, pipeline: list) -> Any:
    return mongo_answer(lambda: [d["_id"] for d in db.d.aggregate(pipeline)])


EXPR = {"$expr": {"$gt": [{"$meta": "score"}, 0.01]}}
DETAILS = {"$expr": {"$gt": [{"$meta": "scoreDetails"}, 0]}}

AFTER = {
    "match": lambda f: [f, {"$match": EXPR}],
    "details": lambda f: [f, {"$match": DETAILS}],
    "behind a limit": lambda f: [f, {"$limit": 3}, {"$match": EXPR}],
    "in an or": lambda f: [f, {"$match": {"$or": [EXPR, {"x": 1}]}}],
    "behind a match": lambda f: [f, {"$match": {"x": {"$gt": 0}}}, {"$match": EXPR}],
    "in a facet": lambda f: [{"$facet": {"f": [f, {"$match": EXPR}]}}],
    "in a lookup": lambda f: [
        {"$lookup": {"from": "d", "as": "z", "pipeline": [f, {"$match": EXPR}]}}
    ],
    "in a union": lambda f: [{"$unionWith": {"coll": "d", "pipeline": [f, {"$match": EXPR}]}}],
}


@pytest.mark.backlog_fixed("RM-10018")
@pytest.mark.parametrize("fusion", sorted(FUSIONS))
@pytest.mark.parametrize("where", sorted(AFTER))
def test_a_match_reading_the_score_in_an_expr_is_refused_after_a_fusion(
    rust_mongo: Any, mongod: Any, fusion: str, where: str
) -> None:
    """mongod 8.2.11 checks a `$match`'s `$expr` against the metadata a query
    can supply, which has no score: 40218 "query requires score metadata, but
    it is not available", whatever set a score before it (`$addFields` and
    the stages after read the score a fusion or `$score` set). This server
    read the score the fusion set and answered."""
    pipeline = AFTER[where](FUSIONS[fusion])
    want = _ids(_db(mongod, "rm10018"), pipeline)
    assert want[0] == "err" and want[1] == 40218, want
    assert _ids(_db(rust_mongo, "rm10018"), pipeline) == want


@pytest.mark.backlog_fixed("RM-10019")
@pytest.mark.parametrize("fusion", sorted(FUSIONS))
def test_a_match_on_a_field_set_from_the_score_finds_the_documents(
    rust_mongo: Any, mongod: Any, fusion: str
) -> None:
    """mongod 8.2.11: `[{$score}, {$addFields: {m: {$meta: "score"}}},
    {$match: {m: {$gt: 0}}}]` finds every document. The hidden field this
    server reads the score from made `m` a rename of it, so the optimizer
    moved the `$match` ahead of the `$addFields`, where `m` is nothing; the
    same pipeline explained overflowed the stack."""
    for match in ({"m": {"$gt": 0}}, {"m": {"$exists": True}}, {"m": {"$lt": 100}}):
        pipeline = [
            FUSIONS[fusion],
            {"$addFields": {"m": {"$meta": "score"}}},
            {"$match": match},
        ]
        want = _ids(_db(mongod, "rm10019"), pipeline)
        assert want[0] == "ok" and want[1], want
        assert _ids(_db(rust_mongo, "rm10019"), pipeline) == want
        project = [FUSIONS[fusion], {"$addFields": {"m": {"$meta": "score"}}}]
        project += [{"$project": {"m": 1}}, {"$match": match}]
        assert _ids(_db(rust_mongo, "rm10019"), project) == _ids(_db(mongod, "rm10019"), project)


def _explained(client: Any, pipeline: list) -> Any:
    reply = _db(client, "rm10019").command(
        "explain", {"aggregate": "d", "pipeline": pipeline, "cursor": {}}
    )
    return [next(iter(s)) for s in reply["stages"]]


@pytest.mark.backlog_fixed("RM-10019")
def test_a_match_on_a_field_set_from_the_score_explains_where_it_stands(
    rust_mongo: Any, mongod: Any
) -> None:
    """The `explain` of the pipeline above lists the `$match` behind the
    `$addFields`, as mongod does."""
    pipeline = [SCORE, {"$addFields": {"m": {"$meta": "score"}}}, {"$match": {"m": {"$gt": 0}}}]
    assert _explained(rust_mongo, pipeline) == _explained(mongod, pipeline)


def _scaled(client: Any, window: dict) -> Any:
    db = _db(client, "rm10020")
    pipeline = [
        {
            "$setWindowFields": {
                "sortBy": {"x": 1},
                "output": {"v": {"$minMaxScaler": {"input": "$x"}, **window}},
            }
        }
    ]
    return mongo_answer(lambda: [d["v"] for d in db.d.aggregate(pipeline)])


@pytest.mark.backlog_fixed("RM-10020")
def test_a_window_function_min_max_scaler_scales_a_window(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 scales each value by the window's least and greatest
    (`$minMaxScaler`, a window function since 8.2): `[0.0, 0.2, 0.4, ...]`
    over the whole partition, `[0.0, 0.5, 0.5, ...]` over `[-1, 1]`. This
    server refused it as an unrecognized window function (code 9)."""
    for window in ({}, {"window": {"documents": [-1, 1]}}, {"window": {"documents": [0, 0]}}):
        want = _scaled(mongod, window)
        assert want[0] == "ok" and len(want[1]) == 6, want
        assert _scaled(rust_mongo, window) == want


def _fusion_with_min_max_scaler(**options: Any) -> dict:
    return {
        "$scoreFusion": {
            "input": {
                "pipelines": {
                    "a": [{"$score": {"score": "$x"}}],
                    "b": [
                        {"$match": {"x": {"$lt": 5}}},
                        {"$score": {"score": {"$multiply": ["$x", 2]}}},
                    ],
                },
                "normalization": "minMaxScaler",
            },
            **options,
        }
    }


MIN_MAX_FUSIONS = {
    "plain": [_fusion_with_min_max_scaler()],
    "weights": [
        _fusion_with_min_max_scaler(combination={"method": "avg", "weights": {"a": 2, "b": 0.5}})
    ],
    "match": [_fusion_with_min_max_scaler(), {"$match": {"y": {"$gt": 1}}}],
    "limit": [_fusion_with_min_max_scaler(), {"$limit": 3}],
}


@pytest.mark.backlog_fixed("RM-10020")
@pytest.mark.parametrize("name", sorted(MIN_MAX_FUSIONS))
def test_a_score_fusion_normalized_by_min_max_scaler_runs_as_the_stages_it_desugars_into(
    rust_mongo: Any, mongod: Any, name: str
) -> None:
    """The `minMaxScaler` half of RM-10011: mongod 8.2.11 desugars a
    `$scoreFusion` with `normalization: "minMaxScaler"` into a window of
    `$minMaxScaler` per input (`maxFunctionMemoryUsageBytes` 80), a `$group`
    and a `$sort`; this server ran it in code of its own and reported none
    of them. With the window function in the engine it runs the same stages:
    the documents, their order, the stages `explain` lists and every memory
    figure agree (a `scoreDetails: true` fusion still counts its closing
    `$sort` 108 bytes a document short, RM-10011's other half)."""
    from tests.backlog.test_rm_found_2026_12_14_rm830 import _listing, _stats

    pipeline = MIN_MAX_FUSIONS[name]
    want = _stats(mongod, pipeline)
    assert want and any("$_internalSetWindowFields" in str(w) for w in want)
    assert _stats(rust_mongo, pipeline) == want
    # A `$limit` behind a fusion leaves the stages before it a different
    # `nReturned` on either normalization (RM-10031), so that listing is
    # compared in `test_a_limit_behind_a_score_fusion_...`.
    for verbosity in ("queryPlanner", "executionStats") if name != "limit" else ("queryPlanner",):
        want = _listing(mongod, pipeline, verbosity)
        assert want and _listing(rust_mongo, pipeline, verbosity) == want
    for client in (mongod, rust_mongo):
        _db(client, "rm10020f")
    ours = _ids(rust_mongo.rm10020f, pipeline)
    assert ours[0] == "ok" and ours == _ids(mongod.rm10020f, pipeline)


@pytest.mark.backlog_fixed("RM-10030")
def test_a_score_normalized_by_min_max_scaler_counts_the_window_it_runs(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11: `[{$score: {score: "$x", normalization: "minMaxScaler"}}]`
    over six documents holds 6410 bytes in its window
    (`maxTotalMemoryUsageBytes`; 26455 over 25); this server held 7178 (and
    29655): 128 bytes a document more. So did a window behind a `$score` and
    an `$addFields` of `{$meta: "score"}` (3466 against 4234): a read of the
    score was cached as a read of the hidden field that carries it, which
    grew the document's cache past 128 bytes, where mongod reads metadata
    and caches nothing."""
    from tests.backlog.test_rm_found_2026_12_14_rm830 import _stats

    window = {"$_internalSetWindowFields": {"sortBy": {"x": -1}, "output": {"z": {"$sum": "$x"}}}}
    pipelines = [
        [{"$score": {"score": "$x", "normalization": "minMaxScaler"}}],
        [{"$score": {"score": "$x"}}, {"$addFields": {"m": {"$meta": "score"}}}, window],
    ]
    for pipeline in pipelines:
        for n in (6, 25):
            want = _stats(mongod, pipeline, n)
            assert want and _stats(rust_mongo, pipeline, n) == want


@pytest.mark.backlog_fixed("RM-10031")
@pytest.mark.parametrize("normalization", ["none", "minMaxScaler"])
def test_a_limit_behind_a_score_fusion_leaves_the_stages_before_it_their_counts(
    rust_mongo: Any, mongod: Any, normalization: str
) -> None:
    """mongod 8.2.11 lists every stage of a `$scoreFusion` followed by a
    `$limit` with `nReturned` 6 (its closing `$sort` takes all six in, and
    keeps three); this server listed the stages before the `$sort` with 3.
    The same holds for a `$rankFusion` (`test_a_limit_behind_a_rank_fusion_...`)."""
    from tests.backlog.test_rm_found_2026_12_14_rm830 import _listing

    fusion = _fusion_with_min_max_scaler()
    fusion["$scoreFusion"]["input"]["normalization"] = normalization
    pipeline = [fusion, {"$limit": 3}]
    want = _listing(mongod, pipeline, "executionStats")
    assert want and _listing(rust_mongo, pipeline, "executionStats") == want


@pytest.mark.backlog_fixed("RM-10031")
def test_a_limit_behind_a_rank_fusion_leaves_the_stages_before_it_their_counts(
    rust_mongo: Any, mongod: Any
) -> None:
    """A `$rankFusion` ends on a `$sort` that takes the `$limit` behind it as
    a `$scoreFusion` does: the stages before it list `nReturned` 6."""
    from tests.backlog.test_rm_found_2026_12_14_rm830 import _listing

    fusion = {
        "$rankFusion": {
            "input": {
                "pipelines": {
                    "a": [{"$sort": {"x": 1}}],
                    "b": [{"$match": {"x": {"$lt": 5}}}, {"$sort": {"y": 1}}],
                }
            }
        }
    }
    pipeline = [fusion, {"$limit": 3}]
    want = _listing(mongod, pipeline, "executionStats")
    assert want and _listing(rust_mongo, pipeline, "executionStats") == want
