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


def _lines(client: Any, ctx: str | None = None) -> list[dict[str, Any]]:
    lines = [json.loads(e) for e in client.admin.command("getLog", "global")["log"]]
    return [e for e in lines if ctx is None or e["ctx"] == ctx]


def _applier_ids(client: Any) -> set[int]:
    return {e["id"] for e in _lines(client, "OplogApplier-0")}


@pytest.mark.backlog_fixed("RM-305")
def test_a_new_set_writes_the_oplog_appliers_step_up_lines(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 (macOS arm64, 2026-12-16): once elected, a new set's
    `OplogApplier-0` thread raises the config's term by a reconfig (4508103,
    6015313, 21353, 51814, 6015315), then finishes the step up (6015310,
    21331), with the creation of each collection the step up makes
    (config.transactions, config.image_collection, config.system.indexBuilds,
    config.system.preimages); this server wrote none of them."""
    wanted = {4508103, 6015313, 21353, 51814, 6015315, 6015310, 21331, 20320, 20345}
    assert wanted <= _applier_ids(mongod_rs)
    assert wanted <= _applier_ids(rust_mongo)
    # The fixture's mongod runs with `--quiet`, which suppresses the lines
    # that say what was written to the oplog (7360103, 7360101): without it,
    # as this server runs, mongod writes them (measured 2026-12-16).
    assert {7360103, 7360101} <= _applier_ids(rust_mongo)
    created = {
        server: {e["attr"]["namespace"] for e in _lines(c, "OplogApplier-0") if e["id"] == 20320}
        & {
            "config.transactions",
            "config.image_collection",
            "config.system.indexBuilds",
            "config.system.preimages",
        }
        for server, c in (("rust", rust_mongo), ("mongod", mongod_rs))
    }
    assert len(created["mongod"]) == 4
    assert created["rust"] == created["mongod"]


@pytest.mark.backlog_fixed("RM-305")
def test_the_step_up_applier_reconfig_names_the_new_term(rust_mongo: Any, mongod_rs: Any) -> None:
    """The reconfig's config is the one in use at term 1, and the step up
    completes at it (21392, 21331)."""
    for client in (rust_mongo, mongod_rs):
        applier = _lines(client, "OplogApplier-0")
        in_use = [e for e in applier if e["id"] == 21392]
        assert [e["attr"]["config"]["term"] for e in in_use] == [1]
        assert [e["attr"] for e in applier if e["id"] == 21331] == [{"term": 1}]
        assert [e["attr"] for e in applier if e["id"] == 6015317] == [
            {"newState": "ConfigReconfiguring", "oldState": "ConfigSteady"},
            {"newState": "ConfigSteady", "oldState": "ConfigReconfiguring"},
        ]
        # The member's `priority` is a double 1.0 that mongod's log writes as 1.
        assert in_use[0]["attr"]["config"]["members"][0]["priority"] == 1
        assert '"priority":1,' in json.dumps(in_use[0]["attr"], separators=(",", ":")) + ","


@pytest.mark.backlog_fixed("RM-305")
def test_a_new_set_writes_the_oplog_marker_and_checkpoint_lines(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 (2026-12-16) writes, between `Creating replication
    oplog` and `ConfigSteady`, the oplog's creation, its visibility thread,
    its markers (an empty collection has none), `local.system.replset`, the
    first stable checkpoint at the initiate entry's timestamp and the lines
    that follow it; and `local.replset.initialSyncId`'s creation between
    `RECOVERING` and the fetcher thread. This server wrote none of them."""
    ids = [12035900, 10621000, 7393203, 22382, 10621110, 5872101, 5872100, 22310, 9036000]
    ids += [7080100, 6608200, 10296101]
    for client in (rust_mongo, mongod_rs):
        rc = {e["id"]: e for e in _lines(client, "ReplCoord-0")}
        assert set(ids) <= set(rc)

    # The attributes that are the same whatever the run.
    def attr(client: Any, ident: int) -> Any:
        return json.dumps(
            [e for e in _lines(client, "ReplCoord-0") if e["id"] == ident][0]["attr"],
            sort_keys=True,
        )

    for i in (22382, 10621110, 9036000, 10296101, 10621000, 7393203):
        assert attr(rust_mongo, i) == attr(mongod_rs, i), i

    # The tables created as the set is initiated, in order, with the
    # options each is created with.
    def created(client: Any) -> list[tuple[str, str, str]]:
        return [
            (
                e["attr"]["namespace"],
                e["attr"]["uuidDisposition"],
                json.dumps(
                    # The oplog's size is a share of the host's memory and disk.
                    {k: v for k, v in e["attr"]["options"].items() if k not in ("uuid", "size")},
                    sort_keys=True,
                ),
            )
            for e in _lines(client, "ReplCoord-0")
            if e["id"] == 20320
        ]

    assert created(rust_mongo) == created(mongod_rs)
    # The checkpoint is at the initiate entry's timestamp, the commit point
    # carries its wall time.
    for client in (rust_mongo, mongod_rs):
        cp = [e for e in _lines(client, "ReplCoord-0") if e["id"] == 22310][0]["attr"]
        ts = cp["initialDataTimestamp"]["$timestamp"]
        assert cp["currStableTimestamp"] == cp["initialDataTimestamp"]
        assert cp["prevStableTimestamp"] == {"$timestamp": {"t": 0, "i": 0}}
        point = [e for e in _lines(client, "ReplCoord-0") if e["id"] == 5872100][0]["attr"]
        text = point["_lastCommittedOpTimeAndWallTime"]
        assert text.startswith(f"{{ ts: Timestamp({ts['t']}, {ts['i']}), t: -1 }}, 20")
    ids_after_recovering = [e["id"] for e in _lines(rust_mongo, "ReplCoord-0")]
    assert ids_after_recovering.index(4280512) < ids_after_recovering.index(
        20320, ids_after_recovering.index(4280512)
    )
    assert ids_after_recovering.index(
        20320, ids_after_recovering.index(4280512)
    ) < ids_after_recovering.index(21299)


@pytest.mark.backlog_fixed("RM-305")
def test_a_new_sets_kill_op_thread_writes_its_start_and_stop(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11's `RstlKillOpThread` starts (21343) and stops (21344)
    killing user operations as the member steps up; this server wrote
    neither."""
    for client in (rust_mongo, mongod_rs):
        ids = [e["id"] for e in _lines(client, "RstlKillOpThread")]
        assert ids[:2] == [21343, 21344]


@pytest.mark.backlog("RM-305")
def test_a_new_sets_kill_op_thread_counts_the_operations_running(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """The kill thread's last line (21340) says how many operations were
    running when the step up stopped it: 4 in each of five initiations of a
    mongod 8.2.11 one-member set (3 at a restart), the initiating command and
    three threads of its own. This server keeps no operation for those
    threads, so it writes no such line rather than a constant; `Skip
    closing connection` (22991, one for each open connection) and the
    engine's own `WiredTiger message`s (22430) between the initiation's lines
    are not written either."""
    for client in (rust_mongo, mongod_rs):
        ids = {e["id"] for e in _lines(client, "RstlKillOpThread")}
        assert 21340 in ids
        assert 22991 in {e["id"] for e in _lines(client, "ReplCoord-0")}
