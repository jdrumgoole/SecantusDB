"""RM-738: the oplog has no age limit.

mongod 8.2.11 holds its oplog to its size and to `--oplogMinRetentionHours`
(default 0, off) and to nothing else; it has no option that truncates by age
(`mongod --oplog-retention-seconds 5` is `unrecognised option`, measured
2026-12-09). This server's `--oplog-retention-seconds` (default 3600) dropped
entries older than that whatever the size, so an idle store lost its oplog's
history in an hour.
"""

from __future__ import annotations

import subprocess
import time
from typing import Any

import pytest

from tests.backlog.conftest import _RS_BANNER, RS_BINARY, drain_output, pymongo
from tests.mongod_reference import _start_watchdog


@pytest.mark.backlog_fixed("RM-738")
def test_an_old_oplog_entry_is_kept_while_the_oplog_is_under_its_size(tmp_path: Any) -> None:
    assert RS_BINARY.exists(), f"{RS_BINARY} is not built"
    proc = subprocess.Popen(
        [
            str(RS_BINARY),
            "--port",
            "0",
            "--storage-path",
            str(tmp_path),
            # mongod has no such option; a server that takes it prunes by age.
            "--oplog-retention-seconds",
            "1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    _start_watchdog(proc, str(tmp_path))
    try:
        assert proc.stdout is not None
        said, banner = [], None
        for _ in range(20):
            line = proc.stdout.readline()
            said.append(line)
            banner = _RS_BANNER.search(line)
            if banner or not line:
                break
        if banner is None:
            # Refused, as mongod refuses an option it does not have.
            assert proc.wait(timeout=20) != 0, said
            assert "--oplog-retention-seconds" in "".join(said), said
            return
        drain_output(proc)
        client = pymongo.MongoClient(banner.group(1), int(banner.group(2)))
        client.rm738.c.insert_one({"_id": 1})
        time.sleep(3)
        client.admin.command("secantusAdmin.pruneOplog", 1)
        held = client.local["oplog.rs"].count_documents({"ns": "rm738.c"})
        assert held >= 1, (
            "an entry past the option's age was truncated from an oplog under its size"
        )
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=20)
        except subprocess.TimeoutExpired:
            proc.kill()
