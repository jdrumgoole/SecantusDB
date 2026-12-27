"""Documents whose sort keys tie, in the order each platform's mongod leaves
them (RM-10037 and RM-10038, found 2026-12-15 working RM-10036), and the order
`$bucketAuto` fills its buckets in (RM-10039).

mongod sorts with its C++ library's `std::sort`, which is not stable, so the
order of tied documents is the library's: libstdc++'s on Linux, libc++'s on
macOS (RM-526), Microsoft's (MSVC STL) on Windows. Before 2026-12-15 the
Windows build of this server sorted as libstdc++ does, and `$sortArray`
sorted stably on every platform. Measured on mongod 8.2.11 for Windows
(Windows 11 build 26300): `find().sort({k: 1})` over n documents
`{_id: i, k: (7 i) % 3}` begins `0, 27, 15, 3, 30, ...` for 40 and
`0, 66, 69, 3, 36, ...` for 100, exactly what MSVC 14.44's own `std::sort`
leaves; `$sortArray` over the same 40 elements leaves them the same way.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer, only_on

SIZES = (20, 40, 100, 300)


def _fill(client: Any, n: int) -> Any:
    client.drop_database("rmties")
    coll = client.rmties[f"c{n}"]
    coll.insert_many([{"_id": i, "k": (i * 7) % 3} for i in range(n)])
    return coll


def _orders(client: Any, n: int) -> dict:
    coll = _fill(client, n)
    top = {"n": 40, "sortBy": {"k": 1}, "output": "$_id"}
    return {
        "find": [d["_id"] for d in coll.find({}, {"_id": 1}).sort("k", 1)],
        "find limit": [d["_id"] for d in coll.find({}, {"_id": 1}).sort("k", 1).limit(37)],
        "$sort": [
            d["_id"] for d in coll.aggregate([{"$addFields": {"z": 1}}, {"$sort": {"k": -1}}])
        ],
        "$sort $limit": [
            d["_id"]
            for d in coll.aggregate([{"$addFields": {"z": 1}}, {"$sort": {"k": 1}}, {"$limit": 37}])
        ],
        "$topN": next(coll.aggregate([{"$group": {"_id": None, "t": {"$topN": top}}}]))["t"],
        "$bottomN": next(coll.aggregate([{"$group": {"_id": None, "t": {"$bottomN": top}}}]))["t"],
    }


@pytest.mark.backlog_fixed("RM-10037")
@pytest.mark.parametrize("n", SIZES)
def test_tied_documents_come_where_mongod_for_windows_leaves_them(
    rust_mongo: Any, mongod: Any, n: int
) -> None:
    """A blocking sort (`find`, `$sort`, with and without a limit) and SBE's
    `$topN` / `$bottomN` leave tied documents where MSVC's `std::sort`
    does, as mongod 8.2.11 for Windows does."""
    only_on("win32", why="the Windows build sorts as MSVC's std::sort does")
    assert _orders(rust_mongo, n) == _orders(mongod, n)


def _sort_array(client: Any, n: int, by: Any) -> list:
    coll = _fill(client, n)
    pipeline = [
        {"$group": {"_id": None, "a": {"$push": {"i": "$_id", "k": "$k"}}}},
        {"$project": {"s": {"$sortArray": {"input": "$a", "sortBy": by}}}},
    ]
    return [e["i"] for e in next(coll.aggregate(pipeline))["s"]]


@pytest.mark.backlog_fixed("RM-10038")
@pytest.mark.parametrize("n", SIZES)
@pytest.mark.parametrize("by", [{"k": 1}, {"k": -1, "i": 1}], ids=["k", "k desc then i"])
def test_sort_array_leaves_ties_where_mongods_std_sort_does(
    rust_mongo: Any, mongod: Any, n: int, by: dict
) -> None:
    """`$sortArray` sorts with `std::sort` and its sort pattern as one
    comparator: past 16 tied elements (libstdc++), 24 (libc++) or 32 (MSVC)
    the order is not the input's. This server sorted stably."""
    assert _sort_array(rust_mongo, n, by) == _sort_array(mongod, n, by)


#: Accumulators whose answer is the order of a bucket's documents.
POSITIONAL = {
    "push": {"$push": "$_id"},
    "pushed docs": {"$push": {"i": "$_id", "k": "$k"}},
    "pushed, some missing": {"$push": "$odd"},
    "first": {"$first": "$_id"},
    "last": {"$last": "$_id"},
    "first, some missing": {"$first": "$odd"},
    "last, some missing": {"$last": "$odd"},
    "firstN": {"$firstN": {"n": 3, "input": "$_id"}},
    "lastN": {"$lastN": {"n": 3, "input": "$_id"}},
    "concatArrays": {"$concatArrays": "$a"},
}


def _bucket_fill(client: Any, keys: list) -> Any:
    client.drop_database("rmties")
    coll = client.rmties.buckets
    coll.insert_many(
        [
            {"_id": i, "k": k, "t": 0, "a": [i, -i], "o": {"same": i, f"f{i % 5}": i}}
            | ({"odd": i} if i % 2 else {})
            for i, k in enumerate(keys)
        ]
    )
    return coll


def _bucket_auto(coll: Any, output: dict, buckets: int = 2, **options: Any) -> list:
    spec = {"groupBy": "$k", "buckets": buckets, "output": output}
    granularity = options.pop("granularity", None)
    if granularity:
        spec["granularity"] = granularity
    # As items, so that a document's field order is compared too.
    return [
        [(k, list(v.items()) if isinstance(v, dict) else v) for k, v in d.items()]
        for d in coll.aggregate([{"$bucketAuto": spec}], **options)
    ]


@pytest.mark.backlog_fixed("RM-10039")
@pytest.mark.parametrize("granularity", [None, "R5", "POWERSOF2"])
@pytest.mark.parametrize("n", SIZES)
def test_bucket_auto_fills_a_bucket_in_input_order(
    rust_mongo: Any, mongod: Any, n: int, granularity: str | None
) -> None:
    """mongod sorts the documents by key to find the buckets, then answers
    `$push`, `$first`, `$last`, `$firstN`, `$lastN` and `$concatArrays` by
    the documents' places in the INPUT: `{groupBy: "$k", buckets: 2}` over 20
    documents `{_id: i, k: (7 i) % 3}` pushes `_id`s 0, 1, 3, 4, 6, ... into
    the first bucket, its keys 0 and 1 interleaved. Measured on mongod 8.2.11
    for Windows and for Linux x86_64 (2026-12-17). This server pushed them in
    key order (0, 3, 6, ..., 1, 4, ...)."""
    keys = [(i * 7) % 3 for i in range(n)]
    got, want = (
        _bucket_auto(_bucket_fill(client, keys), POSITIONAL, granularity=granularity)
        for client in (rust_mongo, mongod)
    )
    assert got == want
    ids = dict(want[0])["push"]
    assert ids == sorted(ids) and {keys[i] for i in ids} == {0, 1}, "not a vacuous comparison"


@pytest.mark.backlog_fixed("RM-10039")
@pytest.mark.parametrize("n", SIZES)
def test_bucket_auto_sorts_tied_keys_as_mongods_std_sort_does(
    rust_mongo: Any, mongod: Any, n: int
) -> None:
    """The other accumulators take a bucket's documents as the key sort left
    them, and that sort is the C++ library's `std::sort`: of tied keys,
    `$topN` keeps the ones it put first, and `$mergeObjects` adds its fields
    in that order. This server sorted the keys stably."""
    output = {
        "topN": {"$topN": {"n": 5, "sortBy": {"t": 1}, "output": "$_id"}},
        "bottomN": {"$bottomN": {"n": 5, "sortBy": {"t": 1}, "output": "$_id"}},
        "names": {
            "$mergeObjects": {
                "$arrayToObject": [[{"k": {"$concat": ["i", {"$toString": "$_id"}]}, "v": 1}]]
            }
        },
    }
    keys = [(i * 7) % 3 for i in range(n)]
    words = [("b", "A", "a", "B", "c", "C")[i % 6] for i in range(n)]
    collation = {"locale": "en", "strength": 2}
    got, want = (
        [
            _bucket_auto(_bucket_fill(client, keys), output),
            _bucket_auto(_bucket_fill(client, words), output | POSITIONAL, collation=collation),
        ]
        for client in (rust_mongo, mongod)
    )
    assert got == want


@pytest.mark.backlog_fixed("RM-10039")
def test_bucket_auto_merges_objects_by_the_place_that_first_set_a_field(
    rust_mongo: Any, mongod: Any
) -> None:
    """`$mergeObjects` in a `$bucketAuto` keeps, for each field, the place of
    the document that FIRST set it: a later one in key order replaces the
    value only when its place in the input is after that one's. Keys 3, 2, 1
    give `same: 2`, where a `$group` behind a `$sort` gives 0. The rule held
    for 527 random buckets on mongod 8.2.11, Windows and Linux."""
    cases = [[3, 2, 1], [1, 3, 2], [2, 3, 1], [1, 0, 1, 0], [5, 4, 3, 2, 1]]
    cases += [[(i * step) % 11 for i in range(30)] for step in (3, 7, 10)]
    output = {"m": {"$mergeObjects": "$o"}}
    got, want = (
        [_bucket_auto(_bucket_fill(client, keys), output, b) for keys in cases for b in (1, 2)]
        for client in (rust_mongo, mongod)
    )
    assert got == want
    assert dict(dict(want[0][0])["m"])["same"] == 2


@pytest.mark.backlog_fixed("RM-10039")
def test_bucket_auto_evaluates_every_document_in_key_order(rust_mongo: Any, mongod: Any) -> None:
    """The arguments are evaluated for every document, in key order, whatever
    the accumulator keeps: of two bad documents the error is the lower key's,
    and a `$first` fails on a document that is not the first. `$mergeObjects`
    refuses a non-object with a code of its own here, 8745900."""
    divide = {"$divide": [1, "$x"]}
    outputs = [
        {"$first": divide},
        {"$last": divide},
        {"$firstN": {"n": 1, "input": divide}},
        {"$lastN": {"n": 1, "input": divide}},
        {"$push": divide},
        {"$mergeObjects": "$x"},
        {"$concatArrays": "$x"},
    ]

    def answers(client: Any) -> list:
        out = []
        for rows in ([(2, 1), (1, 0), (0, "s")], [(0, 1), (1, 1), (2, 0)], [(1, 7), (0, "s")]):
            client.drop_database("rmties")
            coll = client.rmties.errors
            coll.insert_many([{"_id": i, "k": k, "x": x} for i, (k, x) in enumerate(rows)])
            for output in outputs:
                stage = {"$bucketAuto": {"groupBy": "$k", "buckets": 1, "output": {"r": output}}}
                out.append(mongo_answer(lambda c=coll, s=stage: list(c.aggregate([s]))))
        return out

    assert answers(rust_mongo) == answers(mongod)


@pytest.mark.backlog_fixed("RM-10039")
def test_a_spilled_bucket_auto_keeps_mongods_order(rust_mongo: Any, mongod: Any) -> None:
    """Spilled, the sorted runs merge as mongod's do, and a bucket still
    answers by the documents' places in the input."""
    knob = "internalDocumentSourceBucketAutoMaxMemoryBytes"
    output = POSITIONAL | {
        "topN": {"$topN": {"n": 5, "sortBy": {"t": 1}, "output": "$_id"}},
        "m": {"$mergeObjects": "$o"},
    }
    keys = [(i * 7) % 3 for i in range(300)]

    def answer(client: Any) -> list:
        old = client.admin.command({"getParameter": 1, knob: 1})[knob]
        client.admin.command({"setParameter": 1, knob: 20_000})
        try:
            return _bucket_auto(_bucket_fill(client, keys), output, allowDiskUse=True)
        finally:
            client.admin.command({"setParameter": 1, knob: old})

    assert answer(rust_mongo) == answer(mongod)


@pytest.mark.backlog_fixed("RM-10046")
@pytest.mark.parametrize("op", ["$topN", "$bottomN"])
def test_a_bucket_output_takes_top_n(rust_mongo: Any, mongod: Any, op: str) -> None:
    """`$topN` and `$bottomN` are accumulators in the `output` of a `$bucket`
    or a `$bucketAuto` as they are in a `$group`; this server answered 168,
    "Unrecognized expression '$topN'" (found 2026-12-17 working RM-10039).
    Anywhere else in the stage they still are unknown expressions."""
    # The stages below also run nested in each of the sub-pipeline stages.
    good = {"n": 2, "sortBy": {"t": 1, "_id": -1}, "output": "$_id"}
    outputs = [
        {op: good},
        {op: 5},
        {op: [1]},
        {op: {}},
        {op: {k: v for k, v in good.items() if k != "sortBy"}},
        {op: {k: v for k, v in good.items() if k != "output"}},
        {op: good | {"sortBy": "t"}},
        {op: good | {"z": 1}},
        {"$sum": {op: good}},
        {"$push": {"a": {op: good}}},
        {op: good | {"output": {op: good}}},
    ]
    stages: list = []
    for output in outputs:
        out = {"output": {"r": output}}
        stages.append({"$bucket": {"groupBy": "$k", "boundaries": [0, 2, 9]} | out})
        stages.append({"$bucketAuto": {"groupBy": "$k", "buckets": 2} | out})
    stages.append({"$bucket": {"groupBy": {op: good}, "boundaries": [0, 9]}})
    stages.append({"$bucketAuto": {"groupBy": {op: good}, "buckets": 2}})
    stages += [{"$group": {"_id": None, "r": output}} for output in outputs]
    stages += [
        {"$setWindowFields": {"sortBy": {"_id": 1}, "output": {"r": output}}}
        for output in outputs[:3]
    ]
    pipelines = [[stage] for stage in stages]
    pipelines += [[{"$facet": {"f": [stage]}}] for stage in stages]
    for stage in stages:
        join = {"from": "buckets", "pipeline": [stage], "as": "j"}
        union = {"coll": "buckets", "pipeline": [stage]}
        pipelines += [[{"$limit": 1}, {"$lookup": join}], [{"$limit": 1}, {"$unionWith": union}]]

    def answers(client: Any) -> list:
        coll = _bucket_fill(client, [0, 1, 2, 3, 0, 1])
        return [mongo_answer(lambda p=pipeline: list(coll.aggregate(p))) for pipeline in pipelines]

    got, want = answers(rust_mongo), answers(mongod)
    assert got == want
    assert want[0][0] == want[1][0] == "ok"


@pytest.mark.backlog_fixed("RM-10047")
@pytest.mark.parametrize("op", ["$firstN", "$lastN", "$minN", "$maxN"])
def test_a_window_function_without_its_input_is_named(
    rust_mongo: Any, mongod: Any, op: str
) -> None:
    """`{$setWindowFields: {output: {r: {$minN: {n: 1}}}}}` is 5787907,
    "Missing value for 'input'"; this server answered a generic 2 (found
    2026-12-17 working RM-10046). A missing `n` is still named first."""

    def answers(client: Any) -> list:
        coll = _fill(client, 4)
        outputs = [{op: {"n": 1}}, {op: {}}, {op: {"n": 1}, "window": {"documents": [-1, 0]}}]
        stages = [{"$setWindowFields": {"sortBy": {"_id": 1}, "output": {"r": o}}} for o in outputs]
        return [mongo_answer(lambda s=stage: list(coll.aggregate([s]))) for stage in stages]

    got, want = answers(rust_mongo), answers(mongod)
    assert got == want
    assert [a[1] for a in want] == [5787907, 5787906, 5787907]


@pytest.mark.backlog_fixed("RM-10048")
@pytest.mark.parametrize("op", ["$firstN", "$lastN"])
@pytest.mark.parametrize("n", [1, 1.0, {"$literal": 1}, 2, {"$add": [0, 1]}])
@pytest.mark.parametrize("input_", [[3, 1], ["$x"], [], {"$literal": [3, 1]}, "$x"])
def test_first_n_of_one_refuses_a_literal_array_in_a_group(
    rust_mongo: Any, mongod: Any, op: str, n: Any, input_: Any
) -> None:
    """mongod 8.2.11 rewrites a `$group`'s `$firstN` / `$lastN` whose `n` is 1
    to `$first` / `$last` as it optimizes the pipeline, and that one refuses
    a literal array: 40237, "Failed to optimize pipeline". An `n` that only
    folds to 1 rewrites later, after an array of constants has folded, so only
    an array that reads a field fails there."""

    def answer(client: Any) -> tuple:
        coll = _fill(client, 3)
        group = {"$group": {"_id": None, "r": {op: {"n": n, "input": input_}}}}
        return mongo_answer(lambda: list(coll.aggregate([group])))

    assert answer(rust_mongo) == answer(mongod)
