"""The memory figures mongod reads off its C++ object sizes, each platform's
against its own mongod (RM-10036, found 2026-12-15 working RM-10030).

mongod 8.2.11's Windows build (MSVC) sizes its accumulators, its window
functions, a document's metadata, a growing vector and a plan cache entry
otherwise than its Linux one (libstdc++), whose sizes this server counted on
Windows too. Every test here but the `only_on` one compares with the live
mongod of whichever platform it runs on, so CI checks Linux's sizes and a
Windows machine checks Windows'.
"""

from __future__ import annotations

from typing import Any

import pytest
from bson import Code

from tests.backlog.conftest import mongo_answer, only_on


@pytest.mark.backlog_fixed("RM-10036")
def test_a_window_behind_a_score_counts_its_memory_as_mongod_does_on_windows(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 for Windows: the window holds 3442 bytes over six
    documents (13683 over 25); this server counted 3458 (13851), Linux's `$sum`
    and document metadata, until 2026-12-17."""
    only_on("win32", why="mongod's Windows build sizes documents unlike its Linux one")
    from tests.backlog.test_rm_found_2026_12_14_rm830 import _stats

    window = {"$_internalSetWindowFields": {"sortBy": {"x": -1}, "output": {"z": {"$sum": "$x"}}}}
    pipeline = [{"$score": {"score": "$x"}}, window]
    for n in (6, 25):
        want = _stats(mongod, pipeline, n)
        assert want and _stats(rust_mongo, pipeline, n) == want


def _load(client: Any) -> Any:
    client.drop_database("winmem")
    db = client.winmem
    db.c.insert_many([{"_id": i, "k": i % 3, "n": i * 2, "x": float(i)} for i in range(12)])
    db.one.insert_one({"_id": 1, "k": 0, "n": 5, "x": 1.5})
    return db


def _stage(db: Any, coll: str, pipeline: list, name: str, fields: tuple[str, ...]) -> Any:
    """`fields` of the last `name` stage in `pipeline`'s explain."""
    command = {"aggregate": coll, "pipeline": pipeline, "cursor": {}}
    kind, *answer = mongo_answer(
        lambda: db.command({"explain": command, "verbosity": "executionStats"})["stages"]
    )
    if kind != "ok":
        return answer
    stages = [s for s in answer[0] if name in s]
    assert stages, f"no {name} stage in {answer[0]}"
    return [stages[-1].get(f) for f in fields]


_TOP = {"sortBy": {"n": 1}, "output": "$n"}
_MEDIAN = {"input": "$n", "method": "approximate"}
_ACCUMULATORS = {
    "$sum": "$n",
    "$count": {},
    "$avg": "$n",
    "$min": "$n",
    "$max": "$n",
    "$first": "$n",
    "$last": "$n",
    "$push": "$n",
    "$addToSet": "$n",
    "$stdDevPop": "$n",
    "$stdDevSamp": "$n",
    "$firstN": {"n": 2, "input": "$n"},
    "$lastN": {"n": 2, "input": "$n"},
    "$minN": {"n": 2, "input": "$n"},
    "$maxN": {"n": 2, "input": "$n"},
    "$top": _TOP,
    "$bottom": _TOP,
    "$topN": {"n": 2, **_TOP},
    "$bottomN": {"n": 2, **_TOP},
    "$median": _MEDIAN,
    "$percentile": {"p": [0.5], **_MEDIAN},
}
_GROUP_FIELDS = ("maxAccumulatorMemoryUsageBytes", "totalOutputDataSizeBytes")


def _group(db: Any, coll: str, accumulator: dict) -> Any:
    group = {"$group": {"_id": "$k", "r": accumulator}}
    return _stage(db, coll, [{"$_internalInhibitOptimization": {}}, group], "$group", _GROUP_FIELDS)


@pytest.mark.backlog_fixed("RM-10036")
def test_each_classic_accumulator_counts_its_own_size(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 for Windows counts 32 bytes more than Linux's for each
    (a `$sum` 208, not 176), less what a `std::deque` or a tree saves there
    (`$firstN` 8 fewer, `$minN` 8 more, `$top` 24 fewer). `$mergeObjects`
    is sized with them."""
    ours, theirs = _load(rust_mongo), _load(mongod)
    cases = {**_ACCUMULATORS, "$mergeObjects": {"a": "$n"}}
    for coll in ("one", "c"):
        got = {op: _group(ours, coll, {op: arg}) for op, arg in cases.items()}
        assert got == {op: _group(theirs, coll, {op: arg}) for op, arg in cases.items()}


@pytest.mark.backlog_fixed("RM-10036")
def test_a_percentiles_buffer_grows_as_the_builds_vector_does(rust_mongo: Any, mongod: Any) -> None:
    """The MSVC STL's `std::vector` grows by half where libstdc++'s doubles:
    nine doubles have room for nine on Windows and sixteen on Linux."""
    sizes = {}
    for name, client in (("ours", rust_mongo), ("theirs", mongod)):
        client.drop_database("winmem")
        db = client.winmem
        db.n.insert_many([{"_id": i, "k": 0, "n": float(i)} for i in range(70)])
        sizes[name] = [
            _stage(
                db,
                "n",
                [
                    {"$match": {"_id": {"$lt": n}}},
                    {"$_internalInhibitOptimization": {}},
                    {"$group": {"_id": None, "r": {"$median": _MEDIAN}}},
                ],
                "$group",
                _GROUP_FIELDS,
            )
            for n in (1, 2, 3, 5, 7, 9, 10, 14, 17, 20, 29, 33, 43, 65, 70)
        ]
    assert sizes["ours"] == sizes["theirs"]


_WINDOW_FIELDS = ("maxFunctionMemoryUsageBytes", "maxTotalMemoryUsageBytes")


def _window(db: Any, coll: str, output: dict) -> Any:
    spec = {"sortBy": {"n": 1}, "output": {"r": output}}
    return _stage(
        db, coll, [{"$setWindowFields": spec}], "$_internalSetWindowFields", _WINDOW_FIELDS
    )


@pytest.mark.backlog_fixed("RM-10036")
def test_each_window_function_counts_its_own_size(rust_mongo: Any, mongod: Any) -> None:
    """A window that only grows, and one that drops documents, over one
    document and twelve. The functions and windows left out were wrong on
    every platform; RM-10050's and RM-10051's tests below cover them."""
    ours, theirs = _load(rust_mongo), _load(mongod)
    whole, sliding = ["unbounded", "unbounded"], [-1, 1]
    cases = {
        (op, "whole"): {op: a, "window": {"documents": whole}} for op, a in _ACCUMULATORS.items()
    }
    pair = {"$covariancePop": ["$n", "$x"], "$covarianceSamp": ["$n", "$x"]}
    pair["$integral"] = {"input": "$x"}
    for op, arg in pair.items():
        cases[op, "whole"] = {op: arg, "window": {"documents": whole}}
        cases[op, "sliding"] = {op: arg, "window": {"documents": sliding}}
    for op in ("$sum", "$count", "$avg", "$min", "$max", "$push"):
        cases[op, "sliding"] = {op: _ACCUMULATORS[op], "window": {"documents": sliding}}
    cases["$rank", ""] = {"$rank": {}}
    cases["$denseRank", ""] = {"$denseRank": {}}
    cases["$locf", ""] = {"$locf": "$x"}
    cases["$expMovingAvg", ""] = {"$expMovingAvg": {"input": "$n", "N": 3}}
    for coll in ("one", "c"):
        got = {name: _window(ours, coll, output) for name, output in cases.items()}
        assert got == {name: _window(theirs, coll, output) for name, output in cases.items()}
    for op in ("$stdDevPop", "$stdDevSamp"):
        output = {op: "$n", "window": {"documents": sliding}}
        assert _window(ours, "c", output) == _window(theirs, "c", output), op


@pytest.mark.backlog_fixed("RM-10036")
def test_a_plan_cache_entry_is_sized_as_the_platforms_build_sizes_it(
    rust_mongo: Any, mongod: Any
) -> None:
    """`$planCacheStats`' `estimatedSizeBytes`: no figure at all on Windows
    until 2026-12-17. mongod 8.2.11 there counts 4730 for an index name of up
    to 15 characters and 64 more for each 16 past it (Linux 4818, and 4 a
    character)."""
    queries: list[tuple[dict, dict]] = [
        ({"a": 3, "b": 2}, {}),
        ({"a": 3, "b": {"$gt": 1}}, {"sort": [("c", 1)]}),
        ({"a": 3, "b": 2}, {"limit": 2, "skip": 1}),
        ({"a": 3, "b": 2}, {"projection": {"a": 1}, "sort": [("c", 1)], "limit": 3}),
        ({"$or": [{"a": 1, "b": 1}, {"a": 2, "b": 3}]}, {}),
    ]

    def sizes(client: Any, length: int) -> list:
        client.drop_database("winmem")
        coll = client.winmem.p
        coll.insert_many([{"a": i % 7, "b": i % 5, "c": i} for i in range(300)])
        coll.create_index("a", name="a" * length)
        coll.create_index("b")
        out = []
        for query, options in queries:
            list(coll.find(query, **options))
            stats = coll.aggregate([{"$planCacheStats": {}}])
            out.append([entry.get("estimatedSizeBytes") for entry in stats])
            client.winmem.command({"planCacheClear": "p"})
        return out

    for length in (1, 15, 16, 31, 32, 48):
        want = sizes(mongod, length)
        assert all(want) and sizes(rust_mongo, length) == want, length


@pytest.mark.backlog_fixed("RM-10049")
def test_code_with_a_scope_counts_its_holder(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 (Linux x86-64 and Windows) holds JavaScript with a scope
    in an object of 64 bytes beside the code and the scope; this server
    counted the 24 of a string's."""
    only_on("win32", "x86_64", why="not measured on macOS arm64")
    sizes = {}
    for name, client in (("ours", rust_mongo), ("theirs", mongod)):
        client.drop_database("winmem")
        db = client.winmem
        db.js.insert_one({"_id": 1, "k": 0, "n": Code("x" * 20, {"a": 1})})
        sizes[name] = [_group(db, "js", {op: "$n"}) for op in ("$push", "$first", "$min")]
    assert sizes["ours"] == sizes["theirs"]


def _load_more(db: Any) -> None:
    """Beside `_load`'s: strings, which a `Value` keeps on the heap; values
    of mixed types with nulls and a missing field; and a fill field with
    gaps."""
    db.s.insert_many(
        [{"_id": i, "k": i % 2, "n": f"s{i:02d}" * 10, "x": float(i)} for i in range(9)]
    )
    mixed = [None, 1, "str", None, 2.5]
    db.z.insert_many(
        [
            {"_id": i, "k": i % 2, "n": mixed[i % 5] if i % 7 else None, "x": None if i % 3 else i}
            for i in range(14)
        ]
    )
    db.z.insert_one({"_id": 99, "k": 0, "x": 4.0})
    db.y.insert_many(
        [
            {"_id": i, "k": 0, "n": i, "x": float(i) if i in (0, 5, 6, 11) else None}
            for i in range(12)
        ]
    )


_SLIDING = ([-1, 1], [0, 0], [-2, 3], [-3, -1], [1, 2])


@pytest.mark.backlog_fixed("RM-10050")
@pytest.mark.parametrize(
    "op",
    [
        "$addToSet",
        "$setUnion",
        "$concatArrays",
        "$firstN",
        "$lastN",
        "$minN",
        "$maxN",
        "$top",
        "$bottom",
        "$topN",
        "$bottomN",
        "$median",
        "$percentile",
        "$sum",
        "$stdDevPop",
        "$stdDevSamp",
    ],
)
def test_a_sliding_window_counts_the_function_it_runs(
    rust_mongo: Any, mongod: Any, op: str
) -> None:
    """Over `documents: [-1, 1]`, twelve documents: mongod 8.2.11 for Linux
    counts `$addToSet` 256 bytes, `$firstN` 240, `$minN` 264, `$top` 2436 and
    `$median` 208, where this server sized each as a `$sum` (360 to 1728).
    Each is its own size and what it keeps of each value beside its
    executor's queue, held for a moment with the value entering before the
    one leaving goes. Strings are counted once by `$sum` (here twice), and a
    `$stdDevPop` counts its two sums only from its second value (over one
    document 136, here 488)."""
    ours, theirs = _load(rust_mongo), _load(mongod)
    _load_more(ours)
    _load_more(theirs)
    arg = ["$n"] if op in ("$setUnion", "$concatArrays") else _ACCUMULATORS[op]
    if op == "$percentile":
        arg = {**arg, "p": [0.5, 0.9]}
    for coll in ("c", "one", "s", "z"):
        for window in _SLIDING:
            output = {op: arg, "window": {"documents": window}}
            assert _window(ours, coll, output) == _window(theirs, coll, output), (coll, window)


@pytest.mark.backlog_fixed("RM-10050")
@pytest.mark.parametrize("op", ["$median", "$percentile", "$addToSet"])
def test_a_growing_window_counts_what_its_answers_left(
    rust_mongo: Any, mongod: Any, op: str
) -> None:
    """A `$median` up to the current document of twelve: mongod 8.2.11 for
    Linux 440 (Windows 472), here 384 (392). Each answer merges the digest's
    buffer into its centroids, so the next value is counted with one double
    buffered and the centroids merged, not with the buffer a `$group` grows."""
    ours, theirs = _load(rust_mongo), _load(mongod)
    _load_more(ours)
    _load_more(theirs)
    arg = _ACCUMULATORS[op]
    for coll in ("c", "one", "z"):
        for window in (["unbounded", "current"], ["unbounded", 2], ["unbounded", "unbounded"]):
            output = {op: arg, "window": {"documents": window}}
            assert _window(ours, coll, output) == _window(theirs, coll, output), (coll, window)


@pytest.mark.backlog_fixed("RM-10051")
@pytest.mark.parametrize(
    "output",
    [
        {"$linearFill": "$x"},
        {"$first": "$n", "window": {"documents": ["unbounded", "current"]}},
        {"$last": "$n", "window": {"documents": ["unbounded", "current"]}},
        {"$first": "$n", "window": {"documents": ["unbounded", 2]}},
        {"$documentNumber": {}},
    ],
    ids=["linearFill", "first", "last", "firstAhead", "documentNumber"],
)
def test_a_window_stage_counts_the_documents_it_caches(
    rust_mongo: Any, mongod: Any, output: dict
) -> None:
    """Over twelve documents mongod 8.2.11 (Linux and Windows) holds 573 bytes
    for a `$linearFill` and 2292 for a `$first` or `$last` up to the current
    document; this server held 2292 and 382. A `$documentNumber`'s cache was
    40 bytes a document too large: it counted the empty sort key, not the
    one its `$sort` gave."""
    ours, theirs = _load(rust_mongo), _load(mongod)
    _load_more(ours)
    _load_more(theirs)
    for coll in ("c", "y", "z", "one"):
        for by in (None, "$k"):
            spec = {
                "sortBy": {"_id": 1} if coll in ("y", "z") else {"n": 1},
                "output": {"r": output},
            }
            if by:
                spec["partitionBy"] = by
            pipeline = [{"$setWindowFields": spec}]
            got = [
                _stage(db, coll, pipeline, "$_internalSetWindowFields", _WINDOW_FIELDS)
                for db in (ours, theirs)
            ]
            assert got[0] == got[1], (coll, by)
