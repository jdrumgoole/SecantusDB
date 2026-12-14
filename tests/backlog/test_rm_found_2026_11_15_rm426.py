"""Gap tests found while explaining a `$unionWith`'s sub-pipeline (RM-426,
2026-11-15), compared with a live mongod 8.2.11."""

from __future__ import annotations

from typing import Any

import pytest

HASHES = ("queryHash", "planCacheShapeHash", "planCacheKey")


GT2 = {"$match": {"x": {"$gt": 2}}}

DISTINCT_GROUPS = {
    "plain": [GT2, {"$group": {"_id": "$x"}}],
    "first": [GT2, {"$group": {"_id": "$x", "f": {"$first": "$y"}}}],
    "last": [GT2, {"$group": {"_id": "$x", "f": {"$last": "$y"}}}],
    "sorted": [GT2, {"$sort": {"x": -1}}, {"$group": {"_id": "$x"}}],
    "unfiltered_sorted": [{"$sort": {"x": 1}}, {"$group": {"_id": "$x"}}],
}


def _hashes(client: Any, pipeline: list | None = None, index: Any = "x") -> tuple:
    client.drop_database("rm426h")
    db = client.rm426h
    db.d.insert_many([{"_id": n, "x": n, "y": n} for n in range(1, 7)])
    db.d.create_index(index)
    reply = db.command(
        "explain",
        {
            "aggregate": "d",
            "pipeline": pipeline or DISTINCT_GROUPS["plain"],
            "cursor": {},
        },
        verbosity="queryPlanner",
    )
    planner = reply["stages"][0]["$cursor"]["queryPlanner"]
    return tuple(planner[k] for k in HASHES)


@pytest.mark.backlog_fixed("RM-697")
def test_a_distinct_scan_group_hashes_as_mongod_does(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 hashes a `$group` it reads by a `DISTINCT_SCAN`
    (`76A99463` / `09B22F21`, shape `gtx||x||x0fs`); this server hashed the
    same plan as the bare query until RM-697."""
    assert _hashes(rust_mongo) == _hashes(mongod)


@pytest.mark.backlog_fixed("RM-697")
@pytest.mark.parametrize("name", sorted(DISTINCT_GROUPS))
def test_distinct_scan_group_keys_its_sort_reads_and_direction(
    rust_mongo: Any, mongod: Any, name: str
) -> None:
    """The key carries the pipeline's sort, the fields the `$group` reads
    and `1` for `$last` (mongod 8.2.11: `gtx|dx|x||x0fs`, `gtx||x-y||x1fs`)."""
    pipeline = DISTINCT_GROUPS[name]
    index = [("x", 1), ("y", 1)]
    assert _hashes(rust_mongo, pipeline, index) == _hashes(mongod, pipeline, index)


RANK_FUSION = {
    "$rankFusion": {
        "input": {
            "pipelines": {
                "a": [{"$sort": {"x": 1}}],
                "b": [{"$match": {"x": {"$gt": 2}}}, {"$sort": {"x": -1}}, {"$limit": 4}],
            }
        }
    }
}

SCORE_FUSION = {
    "$scoreFusion": {
        "input": {
            "pipelines": {
                "a": [{"$score": {"score": "$x"}}],
                "b": [
                    {"$match": {"x": {"$lt": 5}}},
                    {"$score": {"score": {"$multiply": ["$x", 2]}}},
                ],
            },
            "normalization": "none",
        }
    }
}


def _fusion_explain(client: Any, stage: dict, verbosity: str = "queryPlanner") -> dict:
    client.drop_database("rm426f")
    db = client.rm426f
    db.d.insert_many([{"_id": n, "x": n} for n in range(1, 7)])
    return db.command(
        "explain",
        {"aggregate": "d", "pipeline": [stage], "cursor": {}},
        verbosity=verbosity,
    )


def _union_cursors(reply: dict) -> list:
    """Each `$unionWith`'s `$cursor` query planner, less the timings, and
    the names of the stages after it."""
    out = []
    for stage in reply["stages"]:
        if "$unionWith" not in stage:
            continue
        pipeline = stage["$unionWith"]["pipeline"]
        head = pipeline[0].get("$cursor", {}).get("queryPlanner", {})
        head = {k: v for k, v in head.items() if k != "optimizationTimeMillis"}
        out.append((head, [next(iter(s)) for s in pipeline[1:]]))
    return out


@pytest.mark.backlog_fixed("RM-696")
@pytest.mark.parametrize("stage", [RANK_FUSION, SCORE_FUSION], ids=["rank", "score"])
def test_a_fusion_input_unions_cursor_is_mongods(rust_mongo: Any, mongod: Any, stage: dict) -> None:
    """mongod 8.2.11 explains the input pipeline a fusion's `$unionWith`
    runs as its own query: a `$cursor` over the stages the user wrote, then
    the fusion's. This server listed every stage desugared with no
    `$cursor` until RM-696."""
    want = _union_cursors(_fusion_explain(mongod, stage))
    assert want and _union_cursors(_fusion_explain(rust_mongo, stage)) == want


def _union_counts(reply: dict) -> list:
    return [
        [s.get("nReturned") for s in stage["$unionWith"]["pipeline"][1:]]
        for stage in reply["stages"]
        if "$unionWith" in stage
    ]


@pytest.mark.backlog_fixed("RM-830")
def test_a_fusion_input_unions_stages_count_as_mongod_does(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 counts each stage after a fusion input `$unionWith`'s
    `$cursor` (`nReturned` 4 after a `$limit: 4`); this server listed them
    with no counts until RM-830."""
    want = _union_counts(_fusion_explain(mongod, RANK_FUSION, "executionStats"))
    assert _union_counts(_fusion_explain(rust_mongo, RANK_FUSION, "executionStats")) == want


def _fusion_union_head(client: Any) -> list:
    reply = _fusion_explain(
        client,
        {
            "$rankFusion": {
                "input": {
                    "pipelines": {
                        "a": [{"$sort": {"x": 1}}],
                        "b": [{"$sort": {"x": -1}}],
                    }
                }
            }
        },
    )
    heads = []
    for stage in reply["stages"]:
        if "$unionWith" in stage:
            heads.append(next(iter(stage["$unionWith"]["pipeline"][0])))
    return heads


@pytest.mark.backlog_fixed("RM-696")
def test_a_fusion_input_union_opens_with_its_cursor(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 explains the `$unionWith` a `$rankFusion` input
    pipeline runs in as any other: its pipeline opens with a `$cursor` of
    its own. This server listed the desugared stages with no `$cursor`."""
    heads = _fusion_union_head(mongod)
    assert heads and _fusion_union_head(rust_mongo) == heads


def _fusion_memory(reply: dict) -> list:
    """The memory figures' keys of each window and group stage, top level
    and in each `$unionWith`, in order."""
    out = []

    memory = {
        "$group": "maxAccumulatorMemoryUsageBytes",
        "$_internalSetWindowFields": "maxFunctionMemoryUsageBytes",
    }

    def walk(stages: list) -> None:
        for stage in stages:
            name = next(iter(stage))
            if name == "$unionWith":
                walk(stage[name]["pipeline"][1:])
            elif name in memory:
                out.append((name, sorted(stage.get(memory[name], {}))))

    walk(reply["stages"])
    return out


@pytest.mark.backlog_fixed("RM-830")
def test_a_fusions_stages_report_their_memory_as_mongod_does(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 gives a `$rankFusion`'s `$_internalSetWindowFields`
    its `maxFunctionMemoryUsageBytes` (`a_rank`, `b_rank`) and its `$group`
    its `maxAccumulatorMemoryUsageBytes` (`docs`, `a_score`, `b_score`);
    this server reported them empty until RM-830 ran them in the window
    and group engines."""
    want = _fusion_memory(_fusion_explain(mongod, RANK_FUSION, "executionStats"))
    assert _fusion_memory(_fusion_explain(rust_mongo, RANK_FUSION, "executionStats")) == want


def _rank_function_memory(reply: dict) -> list:
    out = []

    def walk(stages: list) -> None:
        for stage in stages:
            name = next(iter(stage))
            if name == "$unionWith":
                walk(stage[name]["pipeline"][1:])
            elif name == "$_internalSetWindowFields":
                out.append(stage.get("maxFunctionMemoryUsageBytes"))

    walk(reply["stages"])
    return out


@pytest.mark.backlog_fixed("RM-830")
def test_a_fusions_rank_function_memory_is_mongods(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's `$rank` in a `$rankFusion` holds the input's sort key
    (`a_rank: 344` for an int); this server reported nothing until RM-830."""
    want = _rank_function_memory(_fusion_explain(mongod, RANK_FUSION, "executionStats"))
    got = _rank_function_memory(_fusion_explain(rust_mongo, RANK_FUSION, "executionStats"))
    assert want and got == want


def _fusion_sort_size(reply: dict) -> list:
    return [
        s.get("totalDataSizeSortedBytesEstimate")
        for s in reply["stages"]
        if next(iter(s)) == "$sort"
    ]


@pytest.mark.backlog_fixed("RM-830")
def test_a_fusions_sort_reports_its_size_as_mongod_does(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's `$sort` at the end of a `$rankFusion` reports
    `totalDataSizeSortedBytesEstimate` 8208 for six documents (the score
    metadata counted); this server reports 0, its fusion sorts in code of
    its own."""
    want = _fusion_sort_size(_fusion_explain(mongod, RANK_FUSION, "executionStats"))
    assert _fusion_sort_size(_fusion_explain(rust_mongo, RANK_FUSION, "executionStats")) == want
