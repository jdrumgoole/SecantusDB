"""RM-737: a PITR archive proves that nothing was truncated between segments.

The archive is not mongod's, so there is no mongod answer; the rule is its
oplog fetcher's: a batch is taken only when its first entry is the last entry
already held (`OplogStartMissing` otherwise). So each archived segment begins
with the entry the last one ended at, and a restore that finds a segment which
does not is refused by name, as a database missing the entries between would
be wrong without saying so.

The sequence: an archive on, the oplog truncated with the archive off, the
archive on again, then a restore of the whole archive.
"""

from __future__ import annotations

import contextlib
import subprocess
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest

from tests.backlog.conftest import _RS_BANNER, RS_BINARY, drain_output, pymongo
from tests.mongod_reference import _start_watchdog

PAYLOAD = "x" * 100_000


@contextlib.contextmanager
def _server(store: Path, *flags: str) -> Iterator[Any]:
    assert RS_BINARY.exists(), f"{RS_BINARY} is not built"
    proc = subprocess.Popen(
        [
            str(RS_BINARY),
            "--port",
            "0",
            "--storage-path",
            str(store),
            "--oplog-size-mb",
            "1",
            *flags,
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    _start_watchdog(proc, str(store))
    try:
        assert proc.stdout is not None
        said, banner = [], None
        for _ in range(20):
            line = proc.stdout.readline()
            said.append(line)
            banner = _RS_BANNER.search(line)
            if banner or not line:
                break
        assert banner, f"secantusd-mdb did not start: {''.join(said)!r}"
        drain_output(proc)
        client = pymongo.MongoClient(banner.group(1), int(banner.group(2)), directConnection=True)
        yield client
        client.close()
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            proc.kill()


def _fill(client: Any, first: int, count: int) -> None:
    """Write `count` large documents, then hold the oplog to its size."""
    client.app.c.insert_many([{"_id": i, "p": PAYLOAD} for i in range(first, first + count)])
    client.admin.command("secantusAdmin.pruneOplog", 1)


@pytest.mark.backlog_fixed("RM-737")
def test_a_restore_across_a_truncation_is_refused(tmp_path: Any) -> None:
    store, archive = tmp_path / "data", tmp_path / "archive"
    with _server(store, "--oplog-archive-dir", str(archive)) as client:
        client.app.c.insert_one({"_id": 0})
        client.admin.command({"secantusAdmin.archiveBaseSnapshot": 1, "archiveDir": str(archive)})
        _fill(client, 1, 30)
    # The archive off: the oplog is truncated and nothing keeps the entries.
    with _server(store) as client:
        _fill(client, 100, 30)
    with _server(store, "--oplog-archive-dir", str(archive)) as client:
        _fill(client, 200, 30)
    restored = subprocess.run(
        [
            str(RS_BINARY),
            "restore",
            "--source",
            str(archive),
            "--target-dir",
            str(tmp_path / "out"),
        ],
        capture_output=True,
        text=True,
        timeout=300,
    )
    assert restored.returncode != 0, "the restore went across a gap in the archive"
    assert "gap" in restored.stderr, restored.stderr


@pytest.mark.backlog_fixed("RM-737")
def test_a_restore_of_an_archive_kept_throughout_replays_it(tmp_path: Any) -> None:
    """The control: with the archive on for every truncation the segments
    overlap, and the restore replays them."""
    store, archive = tmp_path / "data", tmp_path / "archive"
    with _server(store, "--oplog-archive-dir", str(archive)) as client:
        client.app.c.insert_one({"_id": 0})
        client.admin.command({"secantusAdmin.archiveBaseSnapshot": 1, "archiveDir": str(archive)})
        _fill(client, 1, 30)
    with _server(store, "--oplog-archive-dir", str(archive)) as client:
        _fill(client, 100, 30)
    restored = subprocess.run(
        [
            str(RS_BINARY),
            "restore",
            "--source",
            str(archive),
            "--target-dir",
            str(tmp_path / "out"),
        ],
        capture_output=True,
        text=True,
        timeout=300,
    )
    assert restored.returncode == 0, restored.stderr
