"""A `$lookup` under the command's collation behind the fronts RM-1087 left
classic, explained as SBE runs it: index seeks, projections, dotted sort
keys, and comparisons to documents and arrays (RM-1087), compared with
mongod 8.2.11 (a one-member replica set).

Each shape's whole plan is compared: `queryPlan`, the environment (`slots`)
and the stage text, less the collection UUIDs. A shape that no probe of
mongod's text would keep faithful is left classic and named in
`tasks/backlog-rust-mongodb.md`, not tested here as built.
"""

from __future__ import annotations

import re
from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer
from tests.backlog.test_rm_057_084 import mongod_rs  # noqa: F401 - fixture

_EN = {"collation": {"locale": "en", "strength": 2}}
_JOIN = {"$lookup": {"from": "d", "localField": "a", "foreignField": "b", "as": "z"}}
_LOCAL = [{"_id": n, "a": n, "b": {"c": n}, "s": f"X{n}"} for n in range(1, 4)]
_FOREIGN = [{"_id": n, "b": n} for n in range(1, 3)]
_ASC = [("a", 1)]


def _plan(
    client: Any,
    pipeline: list,
    options: dict,
    index: tuple[list, dict] | None = None,
    verbosity: str = "queryPlanner",
) -> Any:
    """The `$lookup` plan's `queryPlan`, environment and stages, or
    `"classic"` when the reply holds no slot-based plan."""
    client.drop_database("rm1087")
    db = client.rm1087
    db.c.insert_many(_LOCAL)
    db.d.insert_many(_FOREIGN)
    if index:
        db.c.create_index(index[0], **index[1])

    def run() -> Any:
        reply = db.command(
            "explain",
            {"aggregate": "c", "pipeline": pipeline + [_JOIN], "cursor": {}, **options},
            verbosity=verbosity,
        )
        winning = reply.get("queryPlanner", {}).get("winningPlan", {})
        sbe = winning.get("slotBasedPlan")
        if sbe is None:
            return "classic"
        return {
            "queryPlan": winning.get("queryPlan"),
            "slots": sbe["slots"],
            "stages": re.sub(r'@"[0-9a-f-]+"', "@uuid", sbe["stages"]),
        }

    return mongo_answer(run)


def _same(rust: Any, mongod: Any, shapes: dict) -> None:
    """Every shape's plan, from each server, in one comparison."""
    got = {k: _plan(rust, *v) for k, v in shapes.items()}
    want = {k: _plan(mongod, *v) for k, v in shapes.items()}
    # A shape mongod keeps classic must stay classic here; most are SBE.
    assert any(v != ("ok", "classic") for v in want.values())
    assert got == want


def _both(pipeline: list, index: tuple[list, dict] | None = None) -> dict:
    """A shape under the collation and under none."""
    return {"en": (pipeline, _EN, index), "plain": (pipeline, {}, index)}


def _shapes(fronts: dict) -> dict:
    out = {}
    for name, front in fronts.items():
        pipeline, index = front if isinstance(front, tuple) else (front, None)
        for kind, args in _both(pipeline, index).items():
            out[f"{name} / {kind}"] = args
    return out


_COMPARED = {
    "an object": [{"$match": {"b": {"c": 1}}}],
    "an array": [{"$match": {"a": [1, 2]}}],
    "an array of strings": [{"$match": {"a": ["x", "y"]}}],
    "an object of strings and numbers": [{"$match": {"b": {"c": "x", "d": [1, 2.5, "z"]}}}],
    "an object, greater than": [{"$match": {"b": {"$gt": {"c": 1}}}}],
    "an array, less than": [{"$match": {"a": {"$lt": [1]}}}],
    "a dotted path to an array": [{"$match": {"b.c": [1, 2]}}],
    "a dotted path of three to an array": [{"$match": {"b.c.d": [1, 2]}}],
    "a dotted path to an object": [{"$match": {"b.c": {"x": 1}}}],
    "an empty array": [{"$match": {"a": []}}],
    "an empty object": [{"$match": {"b": {}}}],
    "nested empties": [{"$match": {"b": {"x": {}, "y": []}}}],
    "an array past ten elements": [{"$match": {"a": list(range(1, 14))}}],
    "arrays nested past ten levels": [{"$match": {"a": [[[[[[[[[[[1]]]]]]]]]]]}}],
    "doubles, null and booleans": [{"$match": {"a": [1.0, 2.5, 1e20, 0.1, -0.0]}}],
    "null and booleans in an array": [{"$match": {"a": [True, None, False]}}],
    "not greater than an array": [{"$match": {"a": {"$not": {"$gt": [1]}}}}],
    "not equal to an object": [{"$match": {"b": {"$ne": {"c": 1}}}}],
    "an array and an object": [{"$match": {"a": [1], "b": {"c": "x"}}}],
    "an array or an object": [{"$match": {"$or": [{"a": [1]}, {"b": {"c": "x"}}]}}],
    "an in list holding an array": [{"$match": {"a": {"$in": [[1], 2]}}}],
    "an in list of objects": [{"$match": {"b": {"$in": [{"c": 1}, {"c": 2}]}}}],
    "an in list of objects, unsorted and repeated": [
        {"$match": {"b": {"$in": [{"c": 2}, {"c": 1}, {"c": 2}]}}}
    ],
    "an in list of objects of doubles": [{"$match": {"b": {"$in": [{"c": 1.5}, {"c": 2}]}}}],
    "a not-in list of objects": [{"$match": {"b": {"$nin": [{"c": 1}, {"c": 3}]}}}],
    "an in list of an array on a dotted path": [{"$match": {"b.c": {"$in": [[1], 2]}}}],
    "a modulo": [{"$match": {"a": {"$mod": [2, 1]}}}],
    "a type": [{"$match": {"a": {"$type": "number"}}}],
    "a size": [{"$match": {"a": {"$size": 1}}}],
    "an exists": [{"$match": {"a": {"$exists": True}}}],
    "a number, then a skip": [{"$match": {"a": {"$gt": 1}}}, {"$skip": 1}],
    "a number, then a limit": [{"$match": {"a": {"$gt": 1}}}, {"$limit": 2}],
    "an in list, then a limit": [{"$match": {"a": {"$in": [1, 2]}}}, {"$limit": 2}],
}


@pytest.mark.backlog_fixed("RM-1087")
def test_a_lookup_behind_a_document_or_array_comparison_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 prints a document or an array constant as
    `ValuePrinter` does (ten members and ten levels at most), compares it
    under the collator whatever it holds, gives the innermost `traverseF`
    of an array comparison `true`, and takes the collator's slot with the
    filter's, ahead of a skip's or a limit's constant; this server
    explained each of these as a classic `$cursor` and `$lookup`."""
    _same(rust_mongo, mongod_rs, _shapes(_COMPARED))


_PROJECTIONS = {
    "an inclusion": {"a": 1},
    "an inclusion of two": {"a": 1, "s": 1},
    "an exclusion": {"b": 0},
    "a computed field": {"x": {"$add": ["$a", 1]}},
    "a dotted inclusion": {"a": 1, "b.c": 1},
}
_PAGED = {
    "alone": [],
    "a match": [{"$match": {"a": {"$gt": 1}}}],
    "a skip": [{"$skip": 1}],
    "a limit": [{"$limit": 2}],
    "a match and a skip": [{"$match": {"a": {"$gt": 1}}}, {"$skip": 1}],
    "a string match": [{"$match": {"s": "X2"}}],
}


@pytest.mark.backlog_fixed("RM-1087")
def test_a_lookup_behind_a_project_under_a_collation_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 takes the collator's slot ahead of the projection's
    result, and ahead of a skip's constant when a filter is there; this
    server explained a `$project` in front of the `$lookup` as classic."""
    shapes = {
        f"{p} / {f}": (front + [{"$project": spec}], _EN, None)
        for p, spec in _PROJECTIONS.items()
        for f, front in _PAGED.items()
    }
    shapes["a sort, then a projection"] = (
        [{"$sort": {"a": 1}}, {"$project": {"a": 1}}],
        _EN,
        None,
    )
    _same(rust_mongo, mongod_rs, shapes)


_SORTS = {
    "a dotted key": {"b.c": 1},
    "a dotted key, descending": {"b.c": -1},
    "a dotted key and a top-level one": {"b.c": 1, "a": -1},
    "a top-level key and a dotted one": {"a": 1, "b.c": -1},
    "a path of three": {"b.c.d": 1},
}
_TAILS = {
    "alone": [],
    "a limit": [{"$limit": 2}],
    "a skip": [{"$skip": 1}],
    "a projection": [{"$project": {"a": 1}}],
    "a limit and a projection": [{"$limit": 2}, {"$project": {"a": 1, "s": 1}}],
}


@pytest.mark.backlog_fixed("RM-1087")
def test_a_lookup_behind_a_dotted_sort_under_a_collation_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 passes the collator to `getSortKeyAsc` and to
    `getNonLeafSortKeyAsc` of a path's key, and wraps the whole key in
    `collComparisonKey`; this server explained a dotted sort key under a
    collation as classic."""
    shapes = {
        f"{s} / {t}": ([{"$sort": spec}] + tail, _EN, None)
        for s, spec in _SORTS.items()
        for t, tail in _TAILS.items()
    }
    shapes["a match, then a dotted key"] = (
        [{"$match": {"a": {"$gt": 1}}}, {"$sort": {"b.c": 1}}],
        _EN,
        None,
    )
    _same(rust_mongo, mongod_rs, shapes)


_PLAIN = ([("a", 1)], {})
_COLLATED = ([("a", 1)], _EN)
_COLLATED_S = ([("s", 1)], _EN)
_COMPOUND = ([("a", 1), ("s", 1)], _EN)
_GT = {"$match": {"a": {"$gt": 1}}}
_SEEKS = {
    "a point, a plain index": ([{"$match": {"a": 2}}], _PLAIN),
    "a point, a collated index": ([{"$match": {"a": 2}}], _COLLATED),
    "a range, a collated index": ([_GT], _COLLATED),
    "two points, a collated index": ([{"$match": {"a": {"$in": [1, 3]}}}], _COLLATED),
    "three points, a collated index": ([{"$match": {"a": {"$in": [1, 2, 3]}}}], _COLLATED),
    "not equal, a collated index": ([{"$match": {"a": {"$ne": 2}}}], _COLLATED),
    "a string, a collated index": ([{"$match": {"s": "X2"}}], _COLLATED_S),
    "a string of another case": ([{"$match": {"s": "x2"}}], _COLLATED_S),
    "two strings": ([{"$match": {"s": {"$in": ["X1", "X3"]}}}], _COLLATED_S),
    "a string range": ([{"$match": {"s": {"$gt": "X1"}}}], _COLLATED_S),
    "a string between": ([{"$match": {"s": {"$gt": "X1", "$lte": "X3"}}}], _COLLATED_S),
    "a string, a plain index": ([{"$match": {"s": "X2"}}], ([("s", 1)], {})),
    "a compound index": ([{"$match": {"a": 1, "s": "X1"}}], _COMPOUND),
    "a compound index, a range": ([{"$match": {"a": 1, "s": {"$gt": "X0"}}}], _COMPOUND),
    "a compound index, a sort": ([{"$match": {"a": 1}}, {"$sort": {"s": 1}}], _COMPOUND),
    "a range, then a skip": ([_GT, {"$skip": 1}], _COLLATED),
    "a range, then a limit": ([_GT, {"$limit": 1}], _COLLATED),
    "points, then a limit": ([{"$match": {"a": {"$in": [1, 3]}}}, {"$limit": 2}], _COLLATED),
    "points, then a skip": ([{"$match": {"a": {"$in": [1, 3]}}}, {"$skip": 1}], _COLLATED),
    "a range, then a projection": ([_GT, {"$project": {"a": 1, "s": 1}}], _COLLATED),
    "a range, a limit, a projection": ([_GT, {"$limit": 2}, {"$project": {"a": 1}}], _COLLATED),
    "a range, then a sort on it": ([_GT, {"$sort": {"a": -1}}], _COLLATED),
    "a sort the index serves": ([{"$sort": {"a": 1}}], _COLLATED),
    "a descending sort the index serves": ([{"$sort": {"a": -1}}], _COLLATED),
    "a string sort the index serves": ([{"$sort": {"s": 1}}], _COLLATED_S),
    "a residual filter": ([{"$match": {"a": {"$gt": 0}, "s": "X2"}}], _COLLATED),
    "a residual filter, then a limit": (
        [{"$match": {"a": {"$gt": 0}, "s": "X2"}}, {"$limit": 2}],
        _COLLATED,
    ),
}


@pytest.mark.backlog_fixed("RM-1087")
def test_a_lookup_behind_an_index_seek_under_a_collation_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 seeks an index under the command's collation with the
    collation's keys, takes the collator's slot with a multi-interval
    seek's slots (after the unwind's) and before a skip's or a limit's
    constant, and prints a collated index's string bounds as
    `CollationKey(0x...)`; this server explained a `$lookup` behind an index
    seek under a collation as classic."""
    # Under the command's collation only: an index of a collation the
    # query lacks, with a sort, is another shape (not built here).
    shapes = {f"{name} / en": (pipeline, _EN, index) for name, (pipeline, index) in _SEEKS.items()}
    _same(rust_mongo, mongod_rs, shapes)


def _find(client: Any, command: dict, index: tuple[list, dict]) -> Any:
    client.drop_database("rm1087")
    db = client.rm1087
    db.c.insert_many(_LOCAL)
    db.c.create_index(index[0], **index[1])

    def run() -> Any:
        reply = db.command("explain", command, verbosity="queryPlanner")
        winning = reply["queryPlanner"]["winningPlan"]
        return {"winningPlan": winning, "collation": reply["queryPlanner"].get("collation")}

    return mongo_answer(run)


def _bounds(client: Any) -> dict:
    en = _EN["collation"]
    index = ([("s", 1)], _EN)
    filters = {
        "a point": {"s": "X2"},
        "a point of letters in its key": {"s": "zz"},
        "a range": {"s": {"$gt": "X1"}},
        "a range between": {"s": {"$gte": "b", "$lt": "zebra"}},
        "a non-ASCII point": {"s": "é"},
        "an empty-string point": {"s": ""},
        "not equal": {"s": {"$ne": "X1"}},
        "a regex prefix": {"s": {"$regex": "^X"}},
        "a number": {"s": 2},
        "null": {"s": None},
        "a document": {"s": {"c": "x"}},
        "an array": {"s": ["x"]},
    }
    out = {
        name: _find(client, {"find": "c", "filter": f, "collation": en}, index)
        for name, f in filters.items()
    }
    out["a sort"] = _find(
        client,
        {"find": "c", "filter": {"s": {"$gt": "X1"}}, "sort": {"s": -1}, "collation": en},
        index,
    )
    out["a descending index"] = _find(
        client,
        {"find": "c", "filter": {"s": {"$gt": "X1"}}, "collation": en},
        ([("s", -1)], _EN),
    )
    return out


@pytest.mark.backlog_fixed("RM-1087")
def test_a_collated_index_scan_prints_its_string_bounds_as_collation_keys(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 prints the bounds of a collated index with each string
    its collation key in lower-case hex (`CollationKey(0x57160106)`), the
    strings inside a document or array bound the key's bytes, and orders an
    `$in`'s points by the keys; this server printed the strings as given."""
    assert _bounds(rust_mongo) == _bounds(mongod_rs)


# ---------------------------------------------------------------------------
# What RM-1087 measured and left: gap tests, each failing while its item is open.

_BARE = ([("a", 1)], {})


def _lookup_shapes(client: Any, shapes: dict) -> dict:
    return {name: _plan(client, *args) for name, args in shapes.items()}


def _parsed_in(client: Any) -> dict:
    client.drop_database("rm1087")
    db = client.rm1087
    db.c.insert_many(_LOCAL)
    lists = {
        "equal at strength 2": ["x", "X"],
        "unsorted, with a repeat": ["b", "a", "A"],
        "sorted by the collator": ["X3", "a"],
        "a number and strings": [3, "a", 1],
    }

    def run(values: list) -> Any:
        reply = db.command(
            "explain",
            {"find": "c", "filter": {"s": {"$in": values}}, **_EN},
            verbosity="queryPlanner",
        )
        return reply["queryPlanner"]["parsedQuery"]

    return {name: mongo_answer(lambda v=v: run(v)) for name, v in lists.items()}


@pytest.mark.backlog_fixed("RM-10070")
def test_a_collated_in_list_is_sorted_and_deduplicated_by_the_collator(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 sorts the `$in` list of a query under a collation by the
    collator and keeps the first of the members it calls equal
    (`["x", "X"]` is `{$eq: "x"}`; `["b", "a", "A"]` is `["a", "b"]`) in the
    `parsedQuery` and the plan's filter; this server keeps the command's
    order and every member."""
    assert _parsed_in(rust_mongo) == _parsed_in(mongod_rs)


def _collated_in_fronts(client: Any) -> dict:
    fronts = {
        "equal strings": {"s": {"$in": ["x", "X"]}},
        "strings to sort": {"s": {"$in": ["b", "a", "A"]}},
        "not in equal strings": {"s": {"$nin": ["x", "X"]}},
        "documents of strings": {"b": {"$in": [{"c": "B"}, {"c": "a"}]}},
        "documents that are equal": {"b": {"$in": [{"c": "x"}, {"c": "X"}]}},
        "arrays of strings": {"a": {"$in": [["B"], ["a"], "Z", "y"]}},
    }
    return _lookup_shapes(client, {k: ([{"$match": m}], _EN, None) for k, m in fronts.items()})


@pytest.mark.backlog_fixed("RM-10070")
def test_a_lookup_behind_a_collated_in_list_of_strings_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 explains a `$lookup` under a collation behind an `$in`
    of strings (or of documents or arrays holding them) as SBE, its
    `InList` sorted by the collator and de-duplicated, a list left with one
    member an equality (`==[s4] "x"`); this server leaves these classic, as
    its `parsedQuery` lists them as given."""
    assert _collated_in_fronts(rust_mongo) == _collated_in_fronts(mongod_rs)


def _empty_bounds(client: Any) -> dict:
    out = {}
    for name, filt in {
        "less than the empty string": {"s": {"$lt": ""}},
        "at most the empty string": {"s": {"$lte": ""}},
        "at least the empty string": {"s": {"$gte": ""}},
        "above the empty string": {"s": {"$gt": ""}},
        "above the empty string, below a letter": {"s": {"$gt": "", "$lt": "a"}},
        "from the empty string, below a letter": {"s": {"$gte": "", "$lt": "a"}},
        "at most a letter": {"s": {"$lte": "a"}},
        "the empty string and nothing below it": {"s": {"$gte": "", "$lt": ""}},
        "at most the empty string, and below it": {"s": {"$lte": "", "$lt": ""}},
    }.items():
        client.drop_database("rm1087")
        db = client.rm1087
        db.c.insert_many(_LOCAL)
        db.c.create_index([("s", 1)], **_EN)

        def run(f: dict = filt, db: Any = db) -> Any:
            reply = db.command(
                "explain", {"find": "c", "filter": f, **_EN}, verbosity="queryPlanner"
            )
            plan = reply["queryPlanner"]["winningPlan"]
            while "inputStage" in plan:
                plan = plan["inputStage"]
            return plan.get("indexBounds")

        out[name] = mongo_answer(run)
    return out


@pytest.mark.backlog_fixed("RM-10071")
def test_a_collated_index_bounds_the_empty_string_as_the_empty_collation_key(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 scans `{s: {$lt: ""}}` over a collated index from the
    string bracket's start, the empty key (`[CollationKey(0x),
    CollationKey(0x01))`), and `$lte: ""` to the key of the empty string
    (`0x01`); this server bounds the first by nothing and the second by the
    one point."""
    assert _empty_bounds(rust_mongo) == _empty_bounds(mongod_rs)


def _unbuilt_fronts(client: Any) -> dict:
    fronts = {
        "an $expr equality": {"$expr": {"$eq": ["$s", "X1"]}},
        "an $expr comparison": {"$expr": {"$gt": ["$a", 1]}},
        "an $expr not equal": {"$expr": {"$ne": ["$a", 1]}},
        "an $expr at most, a string": {"$expr": {"$lte": ["$s", "X2"]}},
        "an $expr less than, a double": {"$expr": {"$lt": ["$a", 2.5]}},
        "an $expr equal to a literal": {"$expr": {"$eq": ["$a", {"$literal": 1}]}},
        "an $expr equal to a quoted string": {"$expr": {"$eq": ["$s", 'a"b']}},
        "an $or of one field's points": {"$or": [{"a": 1}, {"a": 2}]},
        "an $or of points, unsorted": {"$or": [{"a": 3}, {"a": 1}]},
        "an $or of strings": {"$or": [{"s": "X3"}, {"s": "X1"}, {"s": "b"}]},
        "an $or of points, one a $eq": {"$or": [{"a": 3}, {"a": {"$eq": 1}}]},
        "an $or of points, one repeated": {"$or": [{"a": 1}, {"a": 2}, {"a": 1}]},
        "an $or of two fields": {"$or": [{"a": 1}, {"b": 2}]},
        "a string holding a quote": {"s": 'a"b'},
        "a string holding a backslash": {"s": "a\\b"},
        "an in list of quoted strings": {"s": {"$in": ['a"b', "c\\d"]}},
        "a document holding a quote": {"b": {"c": 'a"b'}},
    }
    shapes = {f"{k} / plain": ([{"$match": m}], {}, None) for k, m in fronts.items()}
    for k in ("an $expr equality", "an $expr comparison", "an $expr at most, a string"):
        shapes[f"{k} / en"] = ([{"$match": fronts[k]}], _EN, None)
    shapes["a quoted string / en"] = ([{"$match": fronts["a string holding a quote"]}], _EN, None)
    shapes["an $expr, then a limit"] = (
        [{"$match": fronts["an $expr comparison"]}, {"$limit": 2}],
        {},
        None,
    )
    shapes["an $expr, then a skip"] = (
        [{"$match": {"$expr": {"$lt": ["$a", 2]}}}, {"$skip": 1}],
        {},
        None,
    )
    shapes["an $expr, then a projection"] = (
        [{"$match": {"$expr": {"$gte": ["$a", 2]}}}, {"$project": {"a": 1}}],
        {},
        None,
    )
    shapes["an $expr, a plain index"] = (
        [{"$match": fronts["an $expr comparison"]}],
        {},
        ([("a", 1)], {}),
    )
    shapes["an $expr and a sort the index serves"] = (
        [{"$match": {"$expr": {"$lte": ["$a", 2]}}}, {"$sort": {"a": -1}}],
        {},
        ([("a", 1)], {}),
    )
    shapes["an $or of points, a plain index"] = (
        [{"$match": fronts["an $or of one field's points"]}],
        {},
        ([("a", 1)], {}),
    )
    return _lookup_shapes(client, shapes)


@pytest.mark.backlog_fixed("RM-10072")
def test_a_lookup_behind_an_expr_or_merged_or_quoted_match_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 explains a `$lookup` behind a `$match` of an `$expr`
    comparing a field to a constant (the collection scan's filter is the
    `$expr` alone, without the `$_internalExpr*` twin that only bounds an
    index; its program is the aggregation expression's three-way comparison,
    under the collator's slot when the constant is a string), of an `$or` its
    optimizer merges into an `$in`, or of a string holding a quote or a
    backslash (printed as written) as SBE; this server left them a classic
    `$cursor` and `$lookup`."""
    assert _unbuilt_fronts(rust_mongo) == _unbuilt_fronts(mongod_rs)


def _sorted_seeks(client: Any) -> dict:
    gt = {"$match": {"a": {"$gt": 1}}}
    shapes = {
        "a sort the index does not serve": ([gt, {"$sort": {"s": 1}}], {}, _BARE),
        "the same, then a limit": ([gt, {"$sort": {"s": 1}}, {"$limit": 2}], {}, _BARE),
        "a dotted sort the index does not serve": ([gt, {"$sort": {"b.c": 1}}], {}, _BARE),
        "a sort the index does not serve, collated": (
            [gt, {"$sort": {"s": 1}}],
            _EN,
            ([("a", 1)], _EN),
        ),
    }
    return _lookup_shapes(client, shapes)


@pytest.mark.backlog_fixed("RM-10073")
def test_a_lookup_behind_an_index_seek_and_a_sort_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 explains a `$lookup` behind a query an index serves and
    a `$sort` on another key (or on a dotted one) as SBE, the sort over the
    fetch, and under the command's collation too; this server builds these."""
    assert _sorted_seeks(rust_mongo) == _sorted_seeks(mongod_rs)


def _collated_index_sorts(client: Any) -> dict:
    gt = {"$match": {"a": {"$gt": 1}}}
    shapes = {
        "a sort the index serves, collated index": (
            [gt, {"$sort": {"a": -1}}],
            {},
            ([("a", 1)], _EN),
        ),
        "a compound collated index, a sort": (
            [{"$match": {"a": 1}}, {"$sort": {"s": 1}}],
            {},
            ([("a", 1), ("s", 1)], _EN),
        ),
        "a compound collated index, a sort and a limit": (
            [{"$match": {"a": 1}}, {"$sort": {"s": 1}}, {"$limit": 2}],
            {},
            ([("a", 1), ("s", 1)], _EN),
        ),
        "an $expr of a string over a collated index": (
            [{"$match": {"$expr": {"$gt": ["$s", "X1"]}}}],
            _EN,
            ([("s", 1)], _EN),
        ),
    }
    return _lookup_shapes(client, shapes)


@pytest.mark.backlog_fixed("RM-10073")
def test_a_collated_index_serves_a_sort_on_numbers_for_a_query_with_no_collation(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 (`computeSortsForScan`): where the index's collation is
    not the query's, only the fields whose bounds can hold a string provide
    no sort, so `{a: {$gt: 1}}` sorted by `{a: -1}` reads the collated index
    `{a: 1}` backward with no `SORT`, while `{a: 1}` sorted by `{s: 1}` over
    a collated `{a: 1, s: 1}` is a `SORT` (`simple`) over the `FETCH`; this
    server treats any collation that differs as serving no sort, so its
    plan (a `SORT` over the index keys) and a `$lookup` behind it differ."""
    assert _collated_index_sorts(rust_mongo) == _collated_index_sorts(mongod_rs)


def _expr_over_collated_index(client: Any) -> dict:
    index = ([("s", 1)], _EN)
    en = _EN["collation"]
    return {
        op: _find(
            client,
            {"find": "c", "filter": {"$expr": {op: ["$s", "X1"]}}, "collation": en},
            index,
        )
        for op in ("$gt", "$eq")
    }


@pytest.mark.backlog_fixed("RM-10083")
def test_an_expr_comparison_of_a_string_bounds_a_collated_index(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 reads a collated index for an `$expr` comparison of a
    string under the index's own collation, its `$_internalExpr*` twin
    giving the bounds (`(CollationKey(0x57140106), MaxKey]`), the `$expr`
    left as the `FETCH`'s filter; this server scans the collection."""
    assert _expr_over_collated_index(rust_mongo) == _expr_over_collated_index(mongod_rs)


def _collated_index_finds(client: Any) -> dict:
    """A `find`'s plan over a collated index, for a query with no collation
    and under the index's: the sort the numbers' bounds keep, the fields the
    string bounds take, and the projections the keys cover."""
    index = ([("a", 1), ("s", 1)], _EN)
    en = _EN["collation"]
    asked = {
        "a range sorted backward": ({"a": {"$gt": 1}}, {"a": -1}, None, None),
        "a point sorted by the next key": ({"a": 1}, {"s": 1}, None, None),
        "a point, its key and a sort": ({"a": 1}, {"a": 1, "s": 1}, None, None),
        "a string range sorted by it": ({"s": {"$gt": "X1"}}, {"a": 1}, None, None),
        "numbers covered": ({"a": {"$gt": 1}}, None, {"a": 1, "_id": 0}, None),
        "a string covered, a point": ({"a": 1}, None, {"a": 1, "s": 1, "_id": 0}, None),
        "a string covered, sorted": ({"a": 1}, {"s": 1}, {"s": 1, "_id": 0}, None),
        "under the index's collation": ({"a": 1}, {"s": 1}, {"s": 1, "_id": 0}, en),
        "the index's collation, a range": ({"a": {"$gt": 1}}, {"a": 1}, None, en),
    }
    out = {}
    for name, (filt, sort, proj, coll) in asked.items():
        cmd: dict = {"find": "c", "filter": filt}
        for key, value in (("sort", sort), ("projection", proj), ("collation", coll)):
            if value:
                cmd[key] = value
        out[name] = _find(client, cmd, index)
    return out


@pytest.mark.backlog_fixed("RM-10073")
def test_a_collated_index_serves_the_sort_and_cover_of_its_number_bounds(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11: a collated index serves a sort, and provides a field
    to a covered projection, only where the field's bounds hold no string,
    document or array (`getFieldsWithStringBounds`)."""
    assert _collated_index_finds(rust_mongo) == _collated_index_finds(mongod_rs)
