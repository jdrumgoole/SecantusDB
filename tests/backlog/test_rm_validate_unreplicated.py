"""`validate` on the oplog and on the other unreplicated namespaces, and
`validate({metadata: true})`, against a one-member mongod 8.2.11 replica set.

Found 2026-12-15 by `tests/test_store_portability.py`, which validates every
collection a store lists: mongod validates `local.oplog.rs` (with
"Skipping verification of the WiredTiger table for the oplog." under
`full`), where this server answered NamespaceNotFound for it although
`listCollections` lists it.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer
from tests.backlog.test_rm_057_084 import mongod_rs  # noqa: F401 - fixture

#: Fields whose values are the store's own, not the answer's shape.
_OWN = ("$clusterTime", "operationTime", "uuid")


def _validate(client: Any, db: str, coll: str, **options: Any) -> tuple:
    """`validate`'s answer, with the store's own values as their kind: the
    record count as whether there is one, the uuid dropped."""

    def run() -> dict:
        reply = client[db].command("validate", coll, **options)
        out = {k: v for k, v in reply.items() if k not in _OWN}
        if "nrecords" in out:
            out["nrecords"] = out["nrecords"] > 0
        return out

    return mongo_answer(run)


@pytest.mark.backlog_fixed("RM-10032")
def test_the_oplog_validates_as_mongods(rust_mongo: Any, mongod_rs: Any) -> None:  # noqa: F811
    """mongod 8.2.11: `valid`, no indexes, its records counted, and under
    `full` the warning that the oplog's table is not verified."""
    for client in (rust_mongo, mongod_rs):
        client["app"]["c"].insert_one({"x": 1})
    options = [{}, {"full": True}, {"checkBSONConformance": True}, {"metadata": True}]
    got = [_validate(rust_mongo, "local", "oplog.rs", **o) for o in options]
    want = [_validate(mongod_rs, "local", "oplog.rs", **o) for o in options]
    assert got == want


@pytest.mark.backlog_fixed("RM-10033")
def test_a_background_validate_of_an_unreplicated_namespace_is_refused(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 refuses `{background: true}` on a namespace it does not
    replicate -- anything in `local`, there or not, and `system.profile` --
    with CommandNotSupported before it looks for the collection."""
    namespaces = [
        ("local", "startup_log"),
        ("local", "oplog.rs"),
        ("local", "not_there"),
        ("app", "system.profile"),
    ]
    got = [_validate(rust_mongo, db, c, background=True) for db, c in namespaces]
    want = [_validate(mongod_rs, db, c, background=True) for db, c in namespaces]
    assert got == want


@pytest.mark.backlog_fixed("RM-10034")
def test_a_metadata_validate_reads_no_records(rust_mongo: Any, mongod_rs: Any) -> None:  # noqa: F811
    """mongod 8.2.11 checks only the catalog under `{metadata: true}`: no
    record or invalid-document counts, every index's key count 0, and each
    index's `spec` empty."""
    for client in (rust_mongo, mongod_rs):
        coll = client["app"]["meta"]
        coll.insert_many([{"_id": i, "a": i} for i in range(3)])
        coll.create_index("a", name="a_1")
    assert _validate(rust_mongo, "app", "meta", metadata=True) == _validate(
        mongod_rs, "app", "meta", metadata=True
    )
