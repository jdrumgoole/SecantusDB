"""A collection's `storageEngine.wiredTiger.configString` is applied to the
collection's WiredTiger table, as mongod 8.2.11 applies it (measured
2026-11-25): after the table's defaults (`type=file,memory_page_max=10m,
split_pct=90,leaf_value_max=64MB,checksum=on,block_compressor=snappy`) and
before `exclusive=true,key_format=q,app_metadata=(formatVersion=1)` and
`log=(enabled=true)`, so it overrides the defaults and not those. A string
WiredTiger parses badly is refused at `create`, as `==` is.
"""

from __future__ import annotations

import pprint
from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer, mongod, rust_mongo  # noqa: F401  (fixtures)
from tests.backlog.test_rm_index_config_string import _config, _normal, _se


def _differences(rust_mongo: Any, mongod: Any, configs: tuple[str, ...]) -> dict:  # noqa: F811
    differences = {}
    for config in configs:
        answers = []
        for client in (mongod, rust_mongo):
            db = client["cfg"]
            db.drop_collection("q")
            answer = mongo_answer(
                lambda d=db, c=config: d.create_collection("q", storageEngine=_se(c))
            )
            if answer[0] == "err":
                answers.append(_normal(answer))
                continue
            table = _config(db.command("collStats", "q")["wiredTiger"]["creationString"])
            answers.append(
                {
                    k: table[k]
                    for k in ("block_compressor", "leaf_page_max", "key_format", "value_format")
                }
            )
        if answers[0] != answers[1]:
            differences[config] = {"mongod": answers[0], "secantusd-mdb": answers[1]}
    return differences


@pytest.mark.backlog_fixed("RM-802")
def test_a_collection_table_is_made_from_its_config_string(rust_mongo: Any, mongod: Any) -> None:  # noqa: F811
    """Fixed by RM-802's first slice: the string overrides the defaults and
    cannot change what follows it, and `==` is refused as mongod refuses it."""
    differences = _differences(
        rust_mongo,
        mongod,
        (
            "block_compressor=zlib,leaf_page_max=8KB",
            "block_compressor=none",
            "key_format=S",
            "app_metadata=(formatVersion=9)",
            "log=(enabled=false)",
            "==",
        ),
    )
    assert not differences, pprint.pformat(differences, width=120)


@pytest.mark.backlog_fixed("RM-802")
def test_a_collection_config_string_sets_its_value_format(rust_mongo: Any, mongod: Any) -> None:  # noqa: F811
    """mongod makes the table with the `value_format` the string names, any
    one WiredTiger accepts, and refuses one it does not."""
    differences = _differences(
        rust_mongo,
        mongod,
        (
            "value_format=S",
            "value_format=8t",
            "value_format=x",
            "value_format=5s",
            "value_format=q",
            "value_format=U",
            "value_format=Z",
        ),
    )
    assert not differences, pprint.pformat(differences, width=120)


def _string_valued_answers(client: Any, value_format: str) -> dict:
    """What a collection whose table holds a string, a number or nothing reads,
    counts and validates as, with one document in it (mongod 8.2.11 stores
    the document as the string WiredTiger keeps, cut at its first NUL)."""
    db = client["cfg_sv"]
    db.drop_collection("q")
    db.create_collection("q", storageEngine={"wiredTiger": {"configString": value_format}})
    db.q.insert_one({"_id": 1, "a": 1})
    checked = db.command("validate", "q")
    return {
        "find": list(db.q.find()),
        "count": db.q.count_documents({}),
        "dup": mongo_answer(lambda: db.q.insert_one({"_id": 1}))[0],
        "index": db.q.create_index("a"),
        "valid": checked["valid"],
        "errors": checked["errors"],
        "nInvalidDocuments": checked["nInvalidDocuments"],
        "nrecords": checked["nrecords"],
        "corruptRecords": checked["corruptRecords"],
    }


@pytest.mark.backlog_fixed("RM-802")
@pytest.mark.parametrize("value_format", ["value_format=S", "value_format=8t", "value_format=5s"])
def test_a_string_valued_collection_reads_back_empty_and_validates_invalid(
    rust_mongo: Any,  # noqa: F811
    value_format: str,
) -> None:
    """`{a: 1}` is `0c 00 00 00 ...`: kept as a C string it is `0c`, and mongod
    8.2.11 on macOS arm64 reads it back as `{}`, counts it, builds an index
    over it and has `validate` name its record as invalid (measured
    2026-12-13). The expected answer is a literal, not a live mongod: a
    second read, an update or a delete of such a record reads whatever follows
    it in the page and mongod may die on it, and the Linux build did on the
    first read (CI, 2026-12-13), so no live comparison can hold."""
    assert _string_valued_answers(rust_mongo, value_format) == {
        "find": [{}],
        "count": 1,
        "dup": "err",
        "index": "a_1",
        "valid": False,
        "errors": ["Detected one or more invalid documents. See logs."],
        "nInvalidDocuments": 1,
        "nrecords": 1,
        "corruptRecords": [1],
    }
