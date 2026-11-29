"""Found while working RM-740 (2026-11-29), measured against mongod 8.2.11."""

from __future__ import annotations

from typing import Any

import pytest


def _budget(client: Any) -> list:
    out = []
    for cmd in (
        {"getParameter": 1, "batchedDeletesTargetBatchTimeMS": 1},
        {"setParameter": 1, "batchedDeletesTargetBatchTimeMS": 0},
        {"getParameter": 1, "batchedDeletesTargetBatchTimeMS": 1},
        {"setParameter": 1, "batchedDeletesTargetBatchTimeMS": 5},
    ):
        reply = client.admin.command(cmd, check=False)
        out.append(
            (reply.get("ok"), reply.get("batchedDeletesTargetBatchTimeMS"), reply.get("was"))
        )
    return out


@pytest.mark.backlog("RM-896")
def test_the_batched_delete_time_budget_is_a_server_parameter(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 reads and sets `batchedDeletesTargetBatchTimeMS` (5 by
    default, 0 for no limit); this server refuses both, keeping a fixed
    5 ms budget no test can pin."""
    want = _budget(mongod_rs)
    assert want == [(1.0, 5, None), (1.0, None, 5), (1.0, 0, None), (1.0, None, 0)], want
    assert _budget(rust_mongo) == want
