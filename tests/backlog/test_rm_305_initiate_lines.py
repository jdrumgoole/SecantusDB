"""Gap test for RM-305: the lines mongod writes on `ReplCoord-0` as a new set
is initiated (`replSetInitiate`), which this server did not write until 2026-12-09."""

from __future__ import annotations

import json
from typing import Any

import pytest


def _repl_ids(client: Any) -> set[int]:
    lines = [json.loads(e) for e in client.admin.command("getLog", "global")["log"]]
    return {e["id"] for e in lines if e["ctx"] == "ReplCoord-0"}


@pytest.mark.backlog_fixed("RM-305")
def test_initiating_a_set_writes_mongods_repl_coord_lines(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 (macOS arm64, 2026-12-09) writes 6015317, 21357 and
    21251 on `ReplCoord-0` while it initiates a one-member set; this server
    wrote only 20459, 5853300 and 4915702 there, and writes all six now."""
    wanted = {6015317, 21357, 21251}
    assert wanted <= _repl_ids(mongod_rs)
    assert wanted <= _repl_ids(rust_mongo)


@pytest.mark.backlog("RM-305")
def test_initiating_a_set_writes_mongods_state_transition_lines(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 (macOS arm64, 2026-12-09) goes on, after `ConfigSteady`,
    to write the config in use (21392), `Found self in config` (21393) and
    each member state transition (21358) on `ReplCoord-0`, on to its
    election; this server writes none of them."""
    wanted = {21392, 21393, 21358}
    assert wanted <= _repl_ids(mongod_rs)
    assert wanted <= _repl_ids(rust_mongo)
