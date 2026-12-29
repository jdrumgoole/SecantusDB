"""mongod's limits on what a request may hold: the nesting of a document, the
components of a field path, the stages of a pipeline, and BSON that is not
BSON. Each is compared at its last accepted size and the one past it.

Measured on 8.2.11, 2026-12-28. Not compared: mongod counts a stored document
read whole (`$$ROOT`, a `$literal`, a `$lookup`'s `as`) as one level of the
result it is put in; the Rust server counts the levels it has, and so refuses
a result over 200 levels a little sooner."""

from __future__ import annotations

import socket
import struct
from typing import Any

import pytest
from bson import Decimal128, MinKey, ObjectId, Timestamp, decode, encode
from pymongo.errors import OperationFailure

from tests.mongod_live.conftest import same


def _path(n: int, name: str = "z") -> str:
    return ".".join([name] * n)


def _nest(n: int, leaf: Any = 1) -> Any:
    for _ in range(n):
        leaf = {"a": leaf}
    return leaf


def _answer(db: Any, cmd: dict[str, Any]) -> Any:
    try:
        reply = db.command(cmd)
    except OperationFailure as e:
        return [e.code, (e.details or {}).get("errmsg")]
    errors = reply.get("writeErrors")
    if errors:
        return [[e["code"], e["errmsg"]] for e in errors]
    return reply.get("cursor", {}).get("firstBatch", "ok")


def _seed(client: Any) -> Any:
    client.drop_database("input_limits")
    db = client.input_limits
    db.c.insert_one(
        {"_id": 1, "a": 1, "s": 1, "q": {"k": 1}, "r": [1, {"z": 1}], "v": 2, "loc": [0, 0]}
    )
    db.c.create_index([("loc", "2dsphere")])
    return db


PATHS = ["z.", "z..y", ".z", "z.$y", "$z", ""] + [_path(n) for n in (180, 181, 199, 200, 201)]


def _agg(*stages: Any, on: str = "c") -> dict[str, Any]:
    return {"aggregate": on, "pipeline": list(stages), "cursor": {}}


def _graph(**named: Any) -> dict[str, Any]:
    spec = {
        "from": "c",
        "startWith": "$a",
        "connectFromField": "a",
        "connectToField": "b",
        "as": "x",
    }
    return {"$graphLookup": {**spec, **named}}


def _near(**named: Any) -> dict[str, Any]:
    near = {"type": "Point", "coordinates": [0, 0]}
    return {"$geoNear": {"near": near, "distanceField": "d", "key": "loc", **named}}


def _densify(**named: Any) -> dict[str, Any]:
    return {"$densify": {"field": "a", "range": {"step": 1, "bounds": "full"}, **named}}


WINDOW = {"sortBy": {"a": 1}, "output": {"n": {"$sum": 1}}}

# Every place a stage or command takes a field path.
PLACES: dict[str, Any] = {
    "unwind": lambda p: [{"$unwind": "$" + p}],
    "unwind index": lambda p: [{"$unwind": {"path": "$a", "includeArrayIndex": p}}],
    "unset": lambda p: [{"$unset": p}],
    "unset list": lambda p: [{"$unset": ["q", p]}],
    "graph as": lambda p: [_graph(**{"as": p})],
    "graph from": lambda p: [_graph(connectFromField=p)],
    "graph to": lambda p: [_graph(connectToField=p)],
    "graph depth": lambda p: [_graph(depthField=p)],
    "graph start": lambda p: [_graph(startWith="$" + p)],
    "graph restrict": lambda p: [_graph(restrictSearchWithMatch={p: 1})],
    "near distance": lambda p: [_near(distanceField=p)],
    "near locs": lambda p: [_near(includeLocs=p)],
    "window partition": lambda p: [{"$setWindowFields": {**WINDOW, "partitionBy": "$" + p}}],
    "window sort": lambda p: [{"$setWindowFields": {**WINDOW, "sortBy": {p: 1}}}],
    "window output": lambda p: [{"$setWindowFields": {**WINDOW, "output": {p: {"$sum": 1}}}}],
    "fill partition": lambda p: [
        {"$fill": {"partitionByFields": [p], "output": {"a": {"value": 1}}}}
    ],
    "fill value": lambda p: [{"$fill": {"output": {p: {"value": 1}}}}],
    "fill method": lambda p: [{"$fill": {"sortBy": {"a": 1}, "output": {p: {"method": "locf"}}}}],
    "densify": lambda p: [_densify(field=p)],
    "densify partition": lambda p: [_densify(partitionByFields=[p])],
    "merge on": lambda p: [{"$merge": {"into": "m", "on": p}}],
    "count": lambda p: [{"$count": p}],
    "facet": lambda p: [{"$facet": {p: []}}],
    "group id": lambda p: [{"$group": {"_id": "$" + p}}],
    "group sum": lambda p: [{"$group": {"_id": None, "n": {"$sum": "$" + p}}}],
    "project": lambda p: [{"$project": {p: 1}}],
    "set": lambda p: [{"$set": {"n": "$" + p}}],
    "match": lambda p: [{"$match": {p: 1}}],
    "sort": lambda p: [{"$sort": {p: 1}}],
}


@pytest.mark.parametrize("place", PLACES)
def test_a_field_path_is_refused_where_a_stage_names_it(
    rust_mongo: Any, mongod: Any, place: str
) -> None:
    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        out = []
        for p in PATHS:
            for on in ("c", "missing"):
                # A missing collection has no index to be near by.
                if place.startswith("near") and on == "missing":
                    continue
                out.append([p[:12], len(p), on, _answer(db, _agg(*PLACES[place](p), on=on))])
        return out

    same(answers(rust_mongo), answers(mongod))


def test_a_filter_a_command_keeps_or_applies_has_its_paths_checked(
    rust_mongo: Any, mongod: Any
) -> None:
    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        out = []
        for p in (_path(180), _path(181), "$z"):
            index = {"key": {"a": 1}, "name": "i" + str(len(p)), "partialFilterExpression": {p: 1}}
            for cmd in (
                {"find": "c", "filter": {p: 1}},
                {"find": "c", "projection": {"r": {"$elemMatch": {p: 1}}}},
                {"createIndexes": "c", "indexes": [index]},
                {"create": "v" + str(len(p)), "validator": {p: 1}},
                {"collMod": "c", "validator": {p: 1}},
                {"update": "c", "updates": [{"q": {"_id": 9}, "u": {"$pull": {"r": {p: 1}}}}]},
            ):
                answer = _answer(db, cmd)
                out.append([len(p), next(iter(cmd)), answer])
        return out

    same(answers(rust_mongo), answers(mongod))


def test_densify_refuses_fields_that_begin_alike(rust_mongo: Any, mongod: Any) -> None:
    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        pairs = [
            ("a", "a"),
            ("a.b", "a"),
            ("ab", "a"),
            ("a", "ab"),
            ("a.", "a"),
            ("a", ""),
            ("a", "b"),
        ]
        return [
            [f, by, _answer(db, _agg(_densify(field=f, partitionByFields=[by])))] for f, by in pairs
        ]

    same(answers(rust_mongo), answers(mongod))


def test_a_document_is_stored_up_to_180_levels(rust_mongo: Any, mongod: Any) -> None:
    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        out: list[Any] = []
        for leaf in (1, {}, []):
            for n in (178, 179, 180, 181):
                key = f"{n}{leaf}"
                deep = _nest(n, leaf)
                for u in ({"$set": {"a": deep["a"]}}, {"a": deep["a"]}):
                    db.w.delete_many({})
                    db.w.insert_one({"_id": key})
                    out.append(
                        _answer(db, {"update": "w", "updates": [{"q": {"_id": key}, "u": u}]})
                    )
                out.append(
                    _answer(db, {"insert": "i", "documents": [{"_id": key, "a": deep["a"]}]})
                )
        # What an update pipeline makes, one level for each stage.
        for n in (179, 180, 181, 199, 200, 201):
            for upsert in (True, False):
                db.w.delete_many({})
                if not upsert:
                    db.w.insert_one({"_id": 1, "a": 1})
                u = [{"$set": {"a": {"b": "$a"}}}] * n
                one = {"q": {"_id": 1}, "u": u, "upsert": upsert}
                out.append([n, upsert, _answer(db, {"update": "w", "updates": [one]})])
        return out

    same(answers(rust_mongo), answers(mongod))


def test_a_result_is_returned_up_to_200_levels(rust_mongo: Any, mongod: Any) -> None:
    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        out = []
        for n in (199, 200, 201):
            wrap = [{"$addFields": {"a": {"b": "$a"}}}] * n
            out.append([n, _answer(db, _agg(*wrap, {"$count": "n"}))])
            reply = _answer(db, _agg(*wrap))
            out.append([n, reply if reply and isinstance(reply[0], int) else "ok"])
        return out

    same(answers(rust_mongo), answers(mongod))


def test_a_pipeline_has_1000_stages_and_20_levels(rust_mongo: Any, mongod: Any) -> None:
    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        out = [
            [n, _answer(db, _agg(*[{"$match": {}}] * n, {"$count": "n"}))] for n in (998, 999, 1000)
        ]
        for n in (19, 20, 21):
            p: list[Any] = []
            for _ in range(n):
                p = [{"$lookup": {"from": "missing", "as": "x", "pipeline": p}}]
            out.append([n, _answer(db, _agg(*p, {"$count": "n"}))])
        return out

    same(answers(rust_mongo), answers(mongod))


def test_a_computed_field_takes_its_parents_place(rust_mongo: Any, mongod: Any) -> None:
    """mongod walks the document once for what a projection keeps and what it
    computes. `find` lost a computed field under an array it also kept."""
    specs: list[dict[str, Any]] = [
        {"v": 1, "q.b": "$s"},
        {"v": 1, "s.b": "$s", "n.b": "$s"},
        {"v": 1, "r": {"z": 1, "b": "$s"}},
        {"v": 1, "r": {"z": 1, "b": {"c": "$s"}}},
        {"v": 1, "q": {"k": {"j": "$s"}}},
        {"_id": 0, "v": 1, "q.b": "$none"},
        {"n.b.c": "$none"},
        {"_id.a": "$s", "v": 1},
    ]

    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        out = []
        for spec in specs:
            out.append(_answer(db, {"find": "c", "projection": spec}))
            for stage in ("$project", "$addFields"):
                out.append(
                    _answer(
                        db,
                        _agg(
                            {
                                stage: spec
                                if stage == "$project"
                                else {k: v for k, v in spec.items() if k not in ("_id", "v")}
                            }
                        ),
                    )
                )
            db.u.delete_many({})
        for u in ({"a.b": "$none"}, {"a": {"b": {"c": "$none"}}}):
            _answer(
                db,
                {"update": "u", "updates": [{"q": {"_id": 1}, "u": [{"$set": u}], "upsert": True}]},
            )
            out.append(list(db.u.find()))
            db.u.delete_many({})
        return out

    same(answers(rust_mongo), answers(mongod))


INDEX_AT = ["i", "x.i", "q.k", "q.n", "q.k.j", "s.i", "r.z", "r.0", "t.i", "t", "_id.a"]


@pytest.mark.parametrize("keep", [False, True])
def test_unwind_nests_the_index_it_adds(rust_mongo: Any, mongod: Any, keep: bool) -> None:
    """`includeArrayIndex: "x.i"` made one field named "x.i"; mongod nests it,
    in place of a parent that is no document."""

    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        db.c.insert_many(
            [{"_id": 2, "t": [5, 6], "q": {"k": 1}, "s": 3, "r": [1]}, {"_id": 3, "t": []}]
        )
        out = []
        for at in INDEX_AT:
            unwind = {"path": "$t", "includeArrayIndex": at, "preserveNullAndEmptyArrays": keep}
            stages = [{"$sort": {"_id": 1}}, {"$unwind": unwind}]
            out.append([at, _answer(db, _agg(*stages))])
            out.append([at, _answer(db, _agg(*stages, {"$match": {at: 1}}))])
        return out

    same(answers(rust_mongo), answers(mongod))


def _send(client: Any, op: int, body: bytes) -> Any:
    host, port = client.address
    with socket.create_connection((host, port), 10) as s:
        s.sendall(struct.pack("<iiii", 16 + len(body), 1, 0, op) + body)
        got = b""
        while len(got) < 4 or len(got) < struct.unpack("<i", got[:4])[0]:
            chunk = s.recv(1 << 16)
            assert chunk, "the connection closed"
            got += chunk
    # An OP_QUERY is answered by an OP_REPLY, an OP_MSG by an OP_MSG.
    assert struct.unpack("<i", got[12:16])[0] == {2013: 2013, 2004: 1}[op]
    reply = decode(got[21:] if op == 2013 else got[36:])
    return [reply.get("ok"), reply.get("code"), reply.get("codeName"), reply.get("errmsg")]


def _doc(elements: bytes) -> bytes:
    return struct.pack("<i", len(elements) + 5) + elements + b"\0"


def _raw_nest(n: int, kind: bytes = b"\x03") -> bytes:
    d = _doc(b"")
    for _ in range(n):
        d = _doc(kind + b"a\0" + d)
    return d


BAD = {
    "unknown type": b"\x63a\0",
    "bool": b"\x08a\0\x02",
    "empty string": b"\x02a\0" + struct.pack("<i", 0),
    "negative string": b"\x02a\0" + struct.pack("<i", -1) + b"\0",
    "string with no end": b"\x02a\0" + struct.pack("<i", 2) + b"xy",
    "code with no end": b"\x0da\0" + struct.pack("<i", 2) + b"xy",
    "long binary": b"\x05a\0" + struct.pack("<i", 999) + b"\0x",
    "short document": b"\x03a\0" + struct.pack("<i", 4) + b"\0",
    "long document": b"\x03a\0" + struct.pack("<i", 6) + b"\0",
    "nested": b"\x03q\0" + _doc(b"\x63a\0"),
}


@pytest.mark.parametrize("bad", [*BAD, "200 levels", "201 levels", "201 arrays"])
def test_a_document_that_cannot_be_read_is_refused_and_none_of_its_batch_stored(
    rust_mongo: Any, mongod: Any, bad: str
) -> None:
    def answers(client: Any) -> list[Any]:
        client.drop_database("input_limits")
        db = client.input_limits
        if bad in BAD:
            doc = _doc(b"\x10_id\0" + struct.pack("<i", 2) + BAD[bad])
        else:
            n, what = bad.split()
            doc = _raw_nest(int(n), b"\x04" if what == "arrays" else b"\x03")
        out = []
        for ordered in (True, False):
            docs = encode({"_id": 1}) + doc + encode({"_id": 3})
            insert = encode({"insert": "c", "ordered": ordered, "$db": "input_limits"})
            sequence = struct.pack("<i", 14 + len(docs)) + b"documents\0" + docs
            out.append(_send(client, 2013, b"\0" * 5 + insert + b"\1" + sequence))
            out.append(sorted(db.c.distinct("_id", {"_id": {"$in": [1, 2, 3]}})))
            db.c.delete_many({})
        find = b"\x02find\0\x02\0\0\0c\0\x03filter\0" + doc + b"\x02$db\0\x02\0\0\0t\0"
        # The filter is itself a level.
        if bad != "200 levels":
            out.append(_send(client, 2013, b"\0" * 5 + _doc(find)))
        hello = _doc(b"\x10isMaster\0\1\0\0\0\x03x\0" + doc)
        if bad != "200 levels":
            query = b"\0" * 4 + b"admin.$cmd\0" + struct.pack("<ii", 0, -1) + hello
            out.append(_send(client, 2004, query))
        return out

    same(answers(rust_mongo), answers(mongod))


def _wrap(n: int, leaf: Any, op: str = "$and") -> Any:
    for _ in range(n):
        leaf = {op: [leaf]}
    return leaf


def _array(n: int, leaf: Any = 1) -> Any:
    for _ in range(n):
        leaf = [leaf]
    return leaf


def _filter(f: Any) -> dict[str, Any]:
    return {"find": "c", "filter": f}


def _update(u: Any) -> dict[str, Any]:
    return {"update": "c", "updates": [{"q": {"_id": 1}, "u": u}]}


def _index(key: Any, name: str, **options: Any) -> dict[str, Any]:
    return {"createIndexes": "c", "indexes": [{"key": key, "name": name, **options}]}


# Every message that quotes the value it refuses.
QUOTED: dict[str, Any] = {
    "size": lambda v: _filter({"a": {"$size": v}}),
    "bits": lambda v: _filter({"a": {"$bitsAllSet": v}}),
    "schema": lambda v: _filter({"$jsonSchema": {"maxLength": v}}),
    "slice": lambda v: _update({"$push": {"n": {"$each": [], "$slice": v}}}),
    "position": lambda v: _update({"$push": {"n": {"$each": [], "$position": v}}}),
    "pop": lambda v: _update({"$pop": {"a": v}}),
    "skip": lambda v: _agg({"$skip": v}),
    "limit": lambda v: _agg({"$limit": v}),
    "mod": lambda v: _filter({"a": {"$mod": v}}),
}


@pytest.mark.parametrize("place", QUOTED)
def test_a_message_quotes_a_value_of_up_to_100_levels(
    rust_mongo: Any, mongod: Any, place: str
) -> None:
    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        values = [f(n) for n in (1, 99, 100, 101, 102, 150) for f in (_array, _nest)]
        return [_answer(db, QUOTED[place](v)) for v in values]

    same(answers(rust_mongo), answers(mongod))


def test_a_partial_filter_has_4_levels(rust_mongo: Any, mongod: Any) -> None:
    leaves = [
        {"a": 1},
        {"a": 1, "b": 2},
        {"a": {"$gt": 1, "$lt": 3}},
        {"a": {"$ne": 1}},
        {"$nor": [{"a": 1}]},
        {"$expr": {"$eq": ["$a", 1]}},
    ]

    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        out = []
        for op in ("$and", "$or"):
            for n in (0, 2, 3, 4, 5, 90):
                for leaf in leaves:
                    name = f"i{len(out)}"
                    spec = _index({name: 1}, name, partialFilterExpression=_wrap(n, leaf, op))
                    out.append(_answer(db, spec))
                    db.c.drop_indexes()
        return out

    same(answers(rust_mongo), answers(mongod))


def test_partial_filters_that_parse_alike_are_one_index(rust_mongo: Any, mongod: Any) -> None:
    x, y, z = {"a": 1}, {"b": 2}, {"c": {"$gt": 3}}
    filters = [
        x,
        {"a": {"$eq": 1.0}},
        {"$and": [{"$and": [x]}]},
        {"$or": [x]},
        {"$and": [x, x]},
        {"$and": [x, {"$or": [x, y]}]},
        {**x, **y},
        {"$and": [y, x]},
        {"$or": [y, x, z]},
        {"$or": [{"$or": [x, y]}, z]},
        {"$or": [{"a": 1}, {"a": 2}]},
        {"a": {"$in": [2, 1]}},
    ]

    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        out = []
        for first in filters:
            for second in filters:
                db.c.drop_indexes()
                out.append(_answer(db, _index({"q": 1}, "one", partialFilterExpression=first)))
                for name in ("one", "two"):
                    out.append(_answer(db, _index({"q": 1}, name, partialFilterExpression=second)))
        return out

    same(answers(rust_mongo), answers(mongod))


def test_an_index_key_value_is_a_number_or_a_plugin(rust_mongo: Any, mongod: Any) -> None:
    values = [None, [1], {"a": 1}, {}, b"x", ObjectId("0" * 24), Timestamp(1, 1), MinKey()]
    values += [True, 0, "", "x", float("nan"), Decimal128("0"), Decimal128("-1"), -1.5, 1]

    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        out = []
        for i, v in enumerate(values):
            out.append(_answer(db, _index({f"k{i}": v}, f"k{i}")))
            made = {"create": f"made{i}", "idIndex": {"key": {"_id": v}, "name": "_id_"}}
            out.append(_answer(db, made))
        for key in ({}, {"": 1}, {"$x": 1}, {"a": 1}, {"_id": 1, "a": 1}, {_path(300): 1}):
            out.append(_answer(db, {"create": "other", "idIndex": {"key": key, "name": "_id_"}}))
        return out

    same(answers(rust_mongo), answers(mongod))


def test_an_id_index_takes_no_option_and_the_collections_collation(
    rust_mongo: Any, mongod: Any
) -> None:
    options: list[dict[str, Any]] = [
        {"x": 1, "v": 3},
        {"v": 3},
        {"v": "x"},
        {"name": 1},
        {"name": ""},
        {"unique": True, "name": ""},
        {"unique": "x"},
        {"unique": True, "prepareUnique": True},
        {"weights": {}, "unique": True},
        {"expireAfterSeconds": -1},
        {"collation": {}},
        {"collation": {"locale": "zz"}},
        {"collation": {"locale": "en"}},
        {"collation": {"locale": "en", "strength": 2}},
        {"collation": {"locale": "simple"}},
        {"clustered": True},
    ]

    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        out = [
            _answer(db, {"create": f"m{i}", "idIndex": s}) for i, s in enumerate(({}, {"key": 1}))
        ]
        for i, option in enumerate(options):
            for key in ({"_id": 1}, {"a": 1}):
                spec = {"key": key, "name": "_id_", **option}
                for given in ({}, {"collation": {"locale": "en"}}):
                    db.drop_collection(f"n{i}")
                    out.append(_answer(db, {"create": f"n{i}", "idIndex": spec, **given}))
        for option in ({"expireAfterSeconds": -1}, {"collation": {}}, {"weights": {}}):
            out.append(_answer(db, _index({"_id": 1}, "_id_", **option)))
        return out

    same(answers(rust_mongo), answers(mongod))


def test_a_window_output_takes_one_function_and_a_window(rust_mongo: Any, mongod: Any) -> None:
    functions: dict[str, Any] = {
        "$sum": 1,
        "$rank": {},
        "$shift": {"output": "$a", "by": 1},
        "$derivative": {"input": "$a"},
        "$expMovingAvg": {"input": "$a", "N": 2},
        "$linearFill": "$a",
        "$firstN": {"n": 1, "input": "$a"},
        "$covariancePop": ["$a", "$a"],
        "$minMaxScaler": {"input": "$a"},
        "$foo": 1,
    }
    whole = {"documents": ["unbounded", "unbounded"]}

    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        outputs: list[Any] = [[], "x", None, {}, {"z": 1}, {"window": {}}, {"window": 1, "z": 1}]
        for op, arg in functions.items():
            outputs += [{op: arg, "z": 1}, {"z": 1, op: arg}, {op: arg, "$avg": 1}]
            outputs += [{"$avg": 1, op: arg}, {op: arg, "$zz": 1}, {op: arg, "window": whole}]
            outputs += [{op: arg, "window": w} for w in (1, None, {}, {"z": 1})]
            outputs += [{op: arg, "window": 1, "z": 1}, {op: arg, "z": 1, "window": 1}]
        window = [{"$setWindowFields": {"sortBy": {"a": 1}, "output": {"x": o}}} for o in outputs]
        return [_answer(db, _agg(stage)) for stage in window]

    same(answers(rust_mongo), answers(mongod))


def test_a_stage_refuses_its_arguments_in_order(rust_mongo: Any, mongod: Any) -> None:
    groups = [{"z": 1}, {"z": {"y": 1}}, {"z": {"$sum": 1}}, {"z": {"$foo": 1}}]
    groups += [{"z": {}}, {"z.y": {"$sum": 1}}, {}]
    nears: list[Any] = [[[1]], {"z": 1}, [1], ["x", "y"], "x", {"type": "Point"}, {}]

    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        db.plain.insert_one({"a": 1})
        out = [_answer(db, _agg({"$group": g})) for g in groups]
        for near in nears:
            for on in ("c", "plain", "missing"):
                stage = {"$geoNear": {"near": near, "distanceField": "d"}}
                out.append(_answer(db, _agg(stage, on=on)))
        return out

    same(answers(rust_mongo), answers(mongod))


def test_a_long_path_is_refused_where_query_settings_apply(rust_mongo: Any) -> None:
    """The settings are looked up by the query's shape, which is taken before
    the command is checked. Only a replica set's mongod takes settings."""
    db = _seed(rust_mongo)
    query = {"find": "c", "filter": {"a": 1}, "projection": {"b": 1}}
    settings = {"queryFramework": "sbe"}
    setting = {"setQuerySettings": {**query, "$db": db.name}, "settings": settings}
    made = rust_mongo.admin.command(setting)
    try:
        for n in (201, 20_000):
            long = {**query, "projection": {_path(n): 1}}
            assert _answer(db, long) == [15, "FieldPath is too long"]
            assert _answer(db, {"explain": long}) == [15, "FieldPath is too long"]
            refused = _answer(db, _agg({"$project": {_path(n): 1}}))
            assert refused == [15, "Invalid $project :: caused by :: FieldPath is too long"]
    finally:
        rust_mongo.admin.command({"removeQuerySettings": made["queryShapeHash"]})


def test_equal_nested_values_are_compared_in_one_pass(rust_mongo: Any, mongod: Any) -> None:
    """Each level once took twice the time of the one inside it."""

    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        db.deep.insert_many([{"_id": i, "a": _nest(170)} for i in range(2)])
        db.deep.update_one({"_id": 0}, {"$min": {"a": _nest(170)}, "$max": {"b": _nest(170)}})
        group = {"_id": None, "low": {"$min": "$a"}, "high": {"$max": "$a"}}
        reply = _answer(db, _agg({"$group": group}, {"$count": "n"}, on="deep"))
        same_value = {"$expr": {"$lte": ["$a", {"$literal": _nest(170)}]}}
        return [reply, db.deep.count_documents(same_value, maxTimeMS=20_000)]

    same(answers(rust_mongo), answers(mongod))


def test_the_deepest_requests_allowed_are_answered(rust_mongo: Any) -> None:
    """The deepest documents, expressions, filters and pipelines a client may
    send each get a reply, a result or a refusal. Not compared with mongod."""
    db = _seed(rust_mongo)

    def expression(n: int, op: str) -> Any:
        e: Any = "$a"
        for _ in range(n):
            e = (
                {op: [e]}
                if op != "$cond"
                else {op: {"if": e, "then": e if n < 8 else 1, "else": 2}}
            )
        return e

    # An operator and its array are two levels each; the command holds five.
    deep = 95
    requests: list[dict[str, Any]] = [
        _agg({"$project": {"x": expression(deep, op)}})
        for op in ("$add", "$and", "$not", "$concatArrays", "$ifNull", "$cond", "$mergeObjects")
    ]
    ors: Any = {"a": 1}
    nots: Any = {"$gt": 5}
    elems: Any = {"$gt": 5}
    for _ in range(90):
        ors = {"$or": [ors]}
        nots = {"$not": nots}
        elems = {"$elemMatch": elems}
    for f in (ors, {"a": nots}, {"r": elems}, {"$expr": expression(deep, "$and")}, _nest(190)):
        requests += [
            {"find": "c", "filter": f},
            _agg({"$match": f}),
            {"count": "c", "query": f},
            {"delete": "c", "deletes": [{"q": {"$and": [{"_id": -1}, f]}, "limit": 1}]},
            {"explain": {"find": "c", "filter": f}},
        ]
    wide = _nest(150, "$a")
    requests += [
        _agg(*[{"$project": {"a": wide}}] * n, tail)
        for n in (2, 5, 60)
        for tail in (
            {"$count": "n"},
            {"$sort": {"a": 1}},
            {"$group": {"_id": "$a"}},
            {"$match": {"a.b": 1}},
            {"$lookup": {"from": "c", "localField": "a", "foreignField": "a", "as": "o"}},
            {"$project": {"q": {"$eq": ["$a", "$a"]}}},
        )
    ]
    requests += [
        {"insert": "d", "documents": [{"_id": 1, **_nest(179)}]},
        {"update": "d", "updates": [{"q": {"_id": 1}, "u": {"$set": {_path(179, "a"): 2}}}]},
        {"update": "d", "updates": [{"q": {"_id": 1}, "u": _nest(179, 3)}]},
        {"createIndexes": "d", "indexes": [{"key": {_path(179, "a"): 1}, "name": "deep"}]},
        {"find": "d", "sort": {"a": 1}},
        {"distinct": "d", "key": "a"},
        _agg({"$group": {"_id": "$a", "n": {"$addToSet": "$a"}}}, on="d"),
        {"delete": "d", "deletes": [{"q": {}, "limit": 0}]},
    ]
    for cmd in requests:
        _answer(db, cmd)  # Answered or refused: either way there is a reply.
    assert db.command("ping")["ok"] == 1
    assert db.c.count_documents({}) == 1
