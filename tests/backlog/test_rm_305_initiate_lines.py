"""Gap test for RM-305: the lines mongod writes on `ReplCoord-0` as a new set
is initiated (`replSetInitiate`), which this server did not write until 2026-12-09."""

from __future__ import annotations

import json
import re
from typing import Any

import pytest


def _repl_ids(client: Any) -> set[int]:
    """The ids written on a `ReplCoord-N` thread. They are the replication
    coordinator's thread pool's workers (r8.2.11,
    `replication_coordinator_external_state_impl.cpp` `makeThreadPool`, a
    `ThreadPool` named by prefix `ReplCoord-`), and which worker takes a task
    is a race: the step up was on `ReplCoord-1` in one run and
    `ReplCoord-0` in the next."""
    lines = [json.loads(e) for e in client.admin.command("getLog", "global")["log"]]
    return {e["id"] for e in lines if re.fullmatch(r"ReplCoord-\d+", e["ctx"])}


@pytest.mark.backlog_fixed("RM-305")
def test_initiating_a_set_writes_mongods_repl_coord_lines(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 (macOS arm64, 2026-12-09) writes 6015317, 21357 and
    21251 on `ReplCoord-0` while it initiates a one-member set; this server
    wrote only 20459, 5853300 and 4915702 there, and writes all six now."""
    wanted = {6015317, 21357, 21251}
    assert wanted <= _repl_ids(mongod_rs)
    assert wanted <= _repl_ids(rust_mongo)


@pytest.mark.backlog_fixed("RM-305")
def test_initiating_a_set_writes_mongods_state_transition_lines(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 (macOS arm64, 2026-12-09) goes on, after `ConfigSteady`,
    to write the config in use (21392), `Found self in config` (21393) and
    each member state transition (21358) on `ReplCoord-0`, on to its
    election; this server wrote none of them, and writes them all now, with
    the replication threads' and the election's lines between (measured
    2026-12-16)."""
    wanted = {7063400, 21392, 21393, 21358, 21306, 4280512, 4615652, 21450, 21363}
    assert wanted <= _repl_ids(mongod_rs)
    assert wanted <= _repl_ids(rust_mongo)


def _applier_ids(client: Any) -> set[int]:
    lines = [json.loads(e) for e in client.admin.command("getLog", "global")["log"]]
    return {e["id"] for e in lines if e["ctx"] == "OplogApplier-0"}


@pytest.mark.backlog("RM-305")
def test_a_new_set_writes_the_oplog_appliers_step_up_lines(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 (macOS arm64, 2026-12-16): once elected, a new set's
    `OplogApplier-0` thread raises the config's term by a reconfig (4508103,
    6015313, 21353, 51814, 6015315), then finishes the step up (6015310,
    21331); this server writes none of them."""
    wanted = {4508103, 6015313, 21353, 51814, 6015315, 6015310, 21331}
    assert wanted <= _applier_ids(mongod_rs)
    assert wanted <= _applier_ids(rust_mongo)
