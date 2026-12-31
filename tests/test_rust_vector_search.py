"""What the Rust MongoDB server's vector search finds: the half of
`$vectorSearch` and the search-index commands Atlas gives to `mongot`, a
process of its own no reference server runs, so these answers come from
MongoDB's documentation. mongod's own half (parsing, metadata, `explain`) is
compared with a live mongod in `tests/mongod_live/test_vector_search.py`."""

from __future__ import annotations

import math
import random
import subprocess
import time
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest
from bson.binary import Binary, BinaryVectorDtype
from pymongo import MongoClient
from pymongo.errors import OperationFailure
from pymongo.operations import SearchIndexModel

from tests.backlog.conftest import RS_BINARY, rust_mongo_server

# CI's `test` job builds no server; the `mdb-binary` job runs this file.
pytestmark = pytest.mark.skipif(
    not RS_BINARY.exists(), reason=f"{RS_BINARY} is not built (./inv rust-binary-build)"
)

DIMENSIONS = 8
COUNT = 400


def _vectors(seed: int = 3) -> list[list[float]]:
    draw = random.Random(seed)
    return [[draw.gauss(0, 1) for _ in range(DIMENSIONS)] for _ in range(COUNT)]


VECTORS = _vectors()


def _model(name: str = "x", similarity: str = "cosine", **more: Any) -> SearchIndexModel:
    vector = {"type": "vector", "path": "v", "numDimensions": DIMENSIONS, "similarity": similarity}
    filters = [{"type": "filter", "path": path} for path in ("g", "tags.name")]
    definition = {"fields": [{**vector, **more}, *filters]}
    return SearchIndexModel(definition, name=name, type="vectorSearch")


@pytest.fixture(scope="module")
def client(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Any]:
    with rust_mongo_server(tmp_path_factory.mktemp("vector") / "store") as client:
        yield client


@pytest.fixture(scope="module")
def coll(client: Any) -> Any:
    coll = client["search"]["c"]
    coll.insert_many(
        {"_id": i, "v": v, "g": i % 4, "tags": [{"name": f"t{i % 5}"}, {"name": "all"}]}
        for i, v in enumerate(VECTORS)
    )
    for similarity in ("cosine", "euclidean", "dotProduct"):
        coll.create_search_index(_model(similarity, similarity))
    return coll


def _find(coll: Any, index: str = "cosine", **changes: Any) -> list[tuple[int, float]]:
    search = {"index": index, "path": "v", "queryVector": VECTORS[0], "limit": 10, **changes}
    if not search.get("exact"):
        search.setdefault("numCandidates", 100)
    score = {"$project": {"s": {"$meta": "vectorSearchScore"}}}
    return [(d["_id"], d["s"]) for d in coll.aggregate([{"$vectorSearch": search}, score])]


def _dot(a: list[float], b: list[float]) -> float:
    return sum(x * y for x, y in zip(a, b, strict=True))


# The scores the documentation gives: "vectorSearchScore" is
# (1 + cos) / 2, (1 + dot) / 2 and 1 / (1 + the euclidean distance).
SCORES = {
    "cosine": lambda a, b: (1 + _dot(a, b) / math.sqrt(_dot(a, a) * _dot(b, b))) / 2,
    "dotProduct": lambda a, b: (1 + _dot(a, b)) / 2,
    "euclidean": lambda a, b: 1 / (1 + math.dist(a, b)),
}


@pytest.mark.parametrize("similarity", SCORES)
def test_an_exact_search_scores_every_document(coll: Any, similarity: str) -> None:
    score = SCORES[similarity]
    query = VECTORS[7]
    expected = sorted(((i, score(query, v)) for i, v in enumerate(VECTORS)), key=lambda e: -e[1])
    got = _find(coll, similarity, queryVector=query, exact=True, limit=25)
    assert [i for i, _ in got] == [i for i, _ in expected[:25]]
    for (_, found), (_, wanted) in zip(got, expected, strict=False):
        assert found == pytest.approx(wanted, rel=1e-5)


@pytest.mark.parametrize("similarity", SCORES)
def test_an_approximate_search_finds_what_an_exact_one_does(coll: Any, similarity: str) -> None:
    met = wanted = 0
    for query in VECTORS[:40]:
        exact = _find(coll, similarity, queryVector=query, exact=True)
        got = _find(coll, similarity, queryVector=query)
        scores = [s for _, s in got]
        assert scores == sorted(scores, reverse=True)
        met += len(set(exact) & set(got))
        wanted += len(exact)
    assert met / wanted > 0.95


def _named(i: int, name: str) -> bool:
    return name in ("all", f"t{i % 5}")


FILTERS: list[tuple[dict[str, Any], Any]] = [
    ({"g": 1}, lambda i: i % 4 == 1),
    ({"g": {"$in": [1, 2]}}, lambda i: i % 4 in (1, 2)),
    ({"g": {"$gt": 0, "$lte": 2}}, lambda i: i % 4 in (1, 2)),
    ({"g": {"$ne": 0}}, lambda i: i % 4 != 0),
    ({"$nor": [{"g": 0}, {"g": 1}]}, lambda i: i % 4 in (2, 3)),
    ({"$or": [{"g": 3}, {"tags.name": "t2"}]}, lambda i: i % 4 == 3 or i % 5 == 2),
    ({"$and": [{"g": 3}, {"tags.name": "t2"}]}, lambda i: i % 4 == 3 and i % 5 == 2),
    ({"tags.name": "all"}, lambda i: _named(i, "all")),
    ({"tags.name": {"$nin": ["t0", "t1"]}}, lambda i: i % 5 > 1),
    ({"g": 9}, lambda i: False),
]


@pytest.mark.parametrize("exact", [True, False])
@pytest.mark.parametrize(("given", "passes"), FILTERS, ids=[repr(f) for f, _ in FILTERS])
def test_a_filter_is_applied_before_the_search(
    coll: Any, given: Any, passes: Any, exact: bool
) -> None:
    # Ahead of it, so that `limit` documents that pass come back.
    everyone = _find(coll, exact=True, limit=COUNT)
    expected = [i for i, _ in everyone if passes(i)][:10]
    got = [i for i, _ in _find(coll, filter=given, exact=exact)]
    if exact:
        assert got == expected
    else:
        assert len(got) == len(expected) and all(passes(i) for i in got)
        assert len(set(got) & set(expected)) >= 0.8 * len(expected)


@pytest.mark.parametrize(
    ("changes", "message"),
    [
        ({"filter": {"nope": 1}}, "Path 'nope' needs to be indexed as filter"),
        (
            {"queryVector": [1.0, 2.0]},
            "indexed with 8 dimensions but queried with 2",
        ),
        ({"path": "w"}, "Path 'w' needs to be indexed as vector"),
    ],
)
def test_what_the_index_does_not_hold_is_refused(coll: Any, changes: Any, message: str) -> None:
    with pytest.raises(OperationFailure) as refused:
        _find(coll, **changes)
    assert refused.value.code == 8
    assert message in str(refused.value)


def test_an_index_that_is_not_there_finds_nothing(coll: Any) -> None:
    assert _find(coll, "none") == []


def test_a_write_is_searched_at_once(client: Any) -> None:
    coll = client["search"]["writes"]
    coll.insert_many({"_id": i, "v": v} for i, v in enumerate(VECTORS[:50]))
    coll.create_search_index(_model())
    query = VECTORS[60]

    def nearest() -> list[int]:
        return [i for i, _ in _find(coll, "x", queryVector=query, limit=1)]

    coll.insert_one({"_id": 60, "v": query})
    assert nearest() == [60]
    coll.update_one({"_id": 60}, {"$set": {"v": [-x for x in query]}})
    assert nearest() != [60]
    coll.update_one({"_id": 5}, {"$set": {"v": query}})
    assert nearest() == [5]
    coll.delete_one({"_id": 5})
    assert nearest() != [5]
    # A document with no vector, or one that is not of the index, is stored
    # and not found.
    coll.insert_many([{"_id": 70}, {"_id": 71, "v": "x"}, {"_id": 72, "v": [1.0, 2.0]}])
    assert not {70, 71, 72} & {i for i, _ in _find(coll, "x", exact=True, limit=100)}


def _packed(v: list[float], kind: BinaryVectorDtype) -> Binary:
    if kind == BinaryVectorDtype.FLOAT32:
        return Binary.from_vector(v, kind)
    if kind == BinaryVectorDtype.INT8:
        return Binary.from_vector([max(-127, min(127, round(x * 40))) for x in v], kind)
    bits = [x > 0 for x in v]
    packed = [sum(b << (7 - i) for i, b in enumerate(bits[:8]))]
    return Binary.from_vector(packed, kind)


@pytest.mark.parametrize("kind", list(BinaryVectorDtype), ids=lambda k: k.name)
def test_binary_vectors(client: Any, kind: BinaryVectorDtype) -> None:
    coll = client["search"][f"binary{kind.name}"]
    coll.insert_many({"_id": i, "v": _packed(v, kind)} for i, v in enumerate(VECTORS[:100]))
    # Bits are compared under "euclidean" alone, by those that differ.
    bits = kind == BinaryVectorDtype.PACKED_BIT
    coll.create_search_index(_model(similarity="euclidean" if bits else "cosine"))
    got = _find(coll, "x", queryVector=_packed(VECTORS[3], kind), exact=True, limit=5)
    assert got[0][1] == pytest.approx(1.0)
    if bits:

        def differ(i: int) -> int:
            return sum((a > 0) != (b > 0) for a, b in zip(VECTORS[i], VECTORS[3], strict=True))

        assert [s for _, s in got] == pytest.approx(
            [1 / (1 + math.sqrt(differ(i))) for i, _ in got]
        )
    else:
        assert got[0][0] == 3


def test_an_index_is_listed_updated_and_dropped(client: Any) -> None:
    db, coll = client["search"], client["search"]["listed"]
    coll.insert_many({"_id": i, "v": v} for i, v in enumerate(VECTORS[:20]))
    assert coll.create_search_indexes([_model("a"), _model("b")]) == ["a", "b"]
    assert [ix["name"] for ix in coll.list_search_indexes()] == ["a", "b"]
    [listed] = coll.list_search_indexes("a")
    assert listed["type"] == "vectorSearch"
    assert (listed["status"], listed["queryable"]) == ("READY", True)
    assert listed["latestDefinition"] == _model().document["definition"]
    assert listed["latestDefinitionVersion"]["version"] == 0

    changed = _model(similarity="euclidean").document["definition"]
    coll.update_search_index("a", changed)
    [listed] = coll.list_search_indexes("a")
    assert listed["latestDefinition"] == changed
    assert listed["latestDefinitionVersion"]["version"] == 1
    near = _find(coll, "a", exact=True, limit=2)[1]
    assert near[1] == pytest.approx(SCORES["euclidean"](VECTORS[0], VECTORS[near[0]]), rel=1e-5)

    coll.drop_search_index("a")
    assert [ix["name"] for ix in coll.list_search_indexes()] == ["b"]
    with pytest.raises(OperationFailure) as gone:
        db.command("dropSearchIndex", "listed", name="a")
    assert gone.value.code == 27
    # They are no indexes of the collection's own, and go with it.
    assert set(coll.index_information()) == {"_id_"}
    coll.drop()
    assert list(coll.list_search_indexes()) == []


def test_a_name_is_taken_once(client: Any) -> None:
    coll = client["search"]["again"]
    coll.insert_one({"_id": 0, "v": VECTORS[0]})
    coll.create_search_index(_model())
    with pytest.raises(OperationFailure) as again:
        coll.create_search_index(_model())
    assert again.value.code == 68


def test_a_large_collection_is_built_behind_the_command(client: Any) -> None:
    coll = client["search"]["large"]
    coll.insert_many({"_id": i, "v": VECTORS[i % COUNT]} for i in range(5000))
    coll.create_search_index(_model())
    end = time.monotonic() + 120
    while next(coll.list_search_indexes("x"))["status"] != "READY":
        assert time.monotonic() < end, "the index was not built"
        time.sleep(0.05)
    assert _find(coll, "x", limit=1)[0][1] == pytest.approx(1.0)


def test_the_index_is_there_after_a_restart(tmp_path: Path) -> None:
    query = VECTORS[9]
    with rust_mongo_server(tmp_path / "store") as client:
        coll = client["search"]["c"]
        coll.insert_many({"_id": i, "v": v} for i, v in enumerate(VECTORS))
        coll.create_search_index(_model())
        coll.delete_one({"_id": 9})
        before = _find(coll, "x", queryVector=query)
        assert before and before[0][0] != 9
    with rust_mongo_server(tmp_path / "store") as client:
        coll = client["search"]["c"]
        assert next(coll.list_search_indexes())["status"] == "READY"
        assert _find(coll, "x", queryVector=query) == before
        coll.insert_one({"_id": 9, "v": query})
        assert _find(coll, "x", queryVector=query, limit=1)[0][0] == 9


def test_what_checks_and_rebuilds_a_store_leaves_its_searches(tmp_path: Path) -> None:
    """A search index's graph and a text index beside it, through `validate`,
    `reIndex`, `compact` and `--repair`: each sound, and each found by."""
    words = ["red", "green", "blue", "grey", "pink"]

    def searches(coll: Any) -> None:
        held = sorted(d["_id"] for d in coll.find({}, {"_id": 1}))
        assert sorted(i for i, _ in _find(coll, "x", exact=True, limit=COUNT)) == held
        assert sorted(i for i, _ in _find(coll, "x", numCandidates=1000, limit=COUNT)) == held
        for word in words:
            found = {d["_id"] for d in coll.find({"$text": {"$search": word}})}
            assert found == {d["_id"] for d in coll.find({"t": word})}
            assert found

    def checked(coll: Any, repairs: bool) -> None:
        searches(coll)
        for how in [{}, {"full": True}, *([{"repair": True}] if repairs else [])]:
            out = coll.database.command("validate", coll.name, **how)
            assert out["valid"], out
            assert (out["errors"], out["warnings"]) == ([], []), out
            assert not out.get("repaired"), out
            assert out["keysPerIndex"] == {
                "_id_": coll.count_documents({}),
                "t_text": coll.count_documents({}),
            }
            searches(coll)

    store = tmp_path / "store"
    with rust_mongo_server(store) as client:
        coll = client["search"]["c"]
        coll.create_index([("t", "text")])
        coll.insert_many({"_id": i, "v": v, "t": words[i % 5]} for i, v in enumerate(VECTORS))
        coll.create_search_index(_model())
        for i in range(0, COUNT, 3):
            coll.update_one({"_id": i}, {"$set": {"v": VECTORS[-i], "t": words[i % 4]}})
        coll.delete_many({"_id": {"$mod": [7, 0]}})
        checked(coll, False)
        client["search"].command("compact", "c", force=True)
        checked(coll, False)
    for args in ([], ["--standalone"]):
        subprocess.run(
            [str(RS_BINARY), "--storage-path", str(store), "--repair"], check=True, timeout=120
        )
        with rust_mongo_server(store, *args) as client:
            coll = client["search"]["c"]
            checked(coll, bool(args))
            coll.update_one({"_id": 1}, {"$set": {"v": VECTORS[2]}})
            if args:
                client["search"].command("reIndex", "c")
                checked(coll, True)
            coll.replace_one({"_id": 7}, {"v": VECTORS[7], "t": "red"}, upsert=True)
            coll.delete_one({"_id": 8})
            checked(coll, bool(args))


@pytest.mark.parametrize(
    "command",
    [
        {"createSearchIndexes": "c", "indexes": [{"name": "s", "definition": {"mappings": {}}}]},
        # Before the collection is looked for, as the drivers' own tests expect
        # of a server without Atlas Search.
        {"createSearchIndexes": "none", "indexes": [{"type": "search", "definition": {}}]},
        {"aggregate": "c", "pipeline": [{"$search": {}}], "cursor": {}},
    ],
    ids=repr,
)
def test_full_text_search_is_atlas_only(client: Any, command: Any) -> None:
    with pytest.raises(OperationFailure) as refused:
        client["search"].command(command)
    assert refused.value.code == 31082


def test_what_a_search_asks_a_role_for(tmp_path: Path) -> None:
    """As mongod 8.2.11 (2026-12-29): a search needs `find` on what it
    searches, `$listSearchIndexes` its own action on the whole database, and
    each command its own on the collection."""
    listing, searching = (
        {"$listSearchIndexes": {}},
        {
            "$vectorSearch": {
                "index": "x",
                "path": "v",
                "queryVector": VECTORS[0],
                "exact": True,
                "limit": 1,
            }
        },
    )
    other = {"$unionWith": {"coll": "c", "pipeline": [searching]}}
    runs = {
        "search": {"aggregate": "c", "pipeline": [searching], "cursor": {}},
        "search beside": {"aggregate": "g", "pipeline": [{"$limit": 1}, other], "cursor": {}},
        "listed": {"aggregate": "c", "pipeline": [listing], "cursor": {}},
        "list": {"listSearchIndexes": "c"},
        "create": {"createSearchIndexes": "c", "indexes": [_model("y").document]},
        "drop": {"dropSearchIndex": "c", "name": "x"},
    }
    roles: dict[str, tuple[list[tuple[str, list[str]]], set[str]]] = {
        "find_c": ([("c", ["find"])], {"search"}),
        "find_g": ([("g", ["find"])], set()),
        "find_both": ([("c", ["find"]), ("g", ["find"])], {"search", "search beside"}),
        "list_c": ([("c", ["listSearchIndexes", "find"])], {"search", "list"}),
        "list_all": ([("", ["listSearchIndexes"])], {"listed", "list"}),
        "create": ([("c", ["createSearchIndexes"])], {"create"}),
        "drop": ([("c", ["dropSearchIndex"])], {"drop"}),
    }
    with rust_mongo_server(tmp_path / "store") as client:
        db = client["search"]
        db["c"].insert_one({"v": VECTORS[0]})
        db["g"].insert_one({})
        db["c"].create_search_index(_model())
        client.admin.command("createUser", "root", pwd="x", roles=["root"])
        for name, (granted, _) in roles.items():
            privileges = [
                {"resource": {"db": "search", "collection": on}, "actions": actions}
                for on, actions in granted
            ]
            db.command("createRole", name, privileges=privileges, roles=[])
            db.command("createUser", name, pwd="x", roles=[name])
    with rust_mongo_server(tmp_path / "store", "--auth") as client:
        host, port = client.address
        for name, (_, allowed) in roles.items():
            with MongoClient(
                host, port, username=name, password="x", authSource="search", directConnection=True
            ) as user:
                ran = set()
                for what, command in runs.items():
                    try:
                        user["search"].command(command)
                        ran.add(what)
                    except OperationFailure as refused:
                        assert refused.code == 13, (name, what, refused)
            assert ran == allowed, name
