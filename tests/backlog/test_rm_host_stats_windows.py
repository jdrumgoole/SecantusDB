"""`hostInfo`, `serverStatus.mem` / `extra_info` and `dbStats`' filesystem
sizes on Windows, compared with the mongod 8.2.11 on the same machine
(RM-10004, measured 2026-12-11 on Windows 11 build 26300).

mongod reads them through `processinfo_windows.cpp`: `GetNativeSystemInfo`,
`GetLogicalProcessorInformation`, `GlobalMemoryStatusEx`,
`GetProcessMemoryInfo`, the registry's `ProcessorNameString`, the OS
version, and `GetDiskFreeSpaceExW` (boost's `space`). This server reported
no `mem` or `extra_info`, zeros for the filesystem, and `hostInfo.os` as
`windows` / `windows` / "".

What the machine decides is compared by value. What belongs to the process
(its working set, its page faults, its page-file use, its address space) or
moves between two reads (free page file, used disk) is compared by name and
type, since the two servers are two processes.

Windows only: Linux and macOS mongod read these from other sources, and
`test_rm_926_host_info_linux.py` / `test_rm_040_split.py` cover them.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import only_on

WHY = "mongod reads these through the Win32 calls of processinfo_windows.cpp"


def _typed(doc: dict) -> list:
    return [(k, type(v).__name__) for k, v in doc.items()]


@pytest.mark.backlog_fixed("RM-10004")
def test_host_info_matches_mongod_on_windows(rust_mongo: Any, mongod: Any) -> None:
    only_on("win32", why=WHY)
    want = mongod.admin.command("hostInfo")
    got = rust_mongo.admin.command("hostInfo")
    for reply in (want, got):
        reply["system"].pop("currentTime")
        reply["system"]["hostname"] = reply["system"]["hostname"].rsplit(":", 1)[0]
    assert (got["os"], got["extra"]) == (want["os"], want["extra"])
    assert [(k, type(v), v) for k, v in got["system"].items()] == [
        (k, type(v), v) for k, v in want["system"].items()
    ]


@pytest.mark.backlog_fixed("RM-10004")
def test_server_status_mem_and_extra_info_on_windows(rust_mongo: Any, mongod: Any) -> None:
    """mongod's `mem` also carries `secureAllocByteCount` /
    `secureAllocBytesInPages`, its secure allocator's, which this server
    does not have and does not report on any platform (procstats.rs)."""
    only_on("win32", why=WHY)
    want = mongod.admin.command("serverStatus")
    got = rust_mongo.admin.command("serverStatus")
    secure = {"secureAllocByteCount", "secureAllocBytesInPages"}
    want_mem = {k: v for k, v in want["mem"].items() if k not in secure}
    assert _typed(got["mem"]) == _typed(want_mem)
    assert (got["mem"]["bits"], got["mem"]["supported"]) == (64, True)
    assert got["mem"]["resident"] > 0
    assert _typed(got["extra_info"]) == _typed(want["extra_info"])
    machine = ("note", "totalPageFileMB", "ramMB")
    assert {k: got["extra_info"][k] for k in machine} == {k: want["extra_info"][k] for k in machine}


@pytest.mark.backlog_fixed("RM-10004")
def test_db_stats_filesystem_sizes_on_windows(rust_mongo: Any, mongod: Any) -> None:
    """Both stores live on the test temp drive, so the capacity is the same
    number; what is used moves between the two reads, so it is only
    checked to be a real share of that capacity."""
    only_on("win32", why=WHY)
    answers = []
    for client in (mongod, rust_mongo):
        db = client["rm10004"]
        db.c.insert_one({"a": 1})
        stats = db.command("dbStats")
        answers.append((stats["fsUsedSize"], stats["fsTotalSize"]))
        client.drop_database("rm10004")
    (want_used, want_total), (got_used, got_total) = answers
    assert got_total == want_total
    assert 0 < got_used <= got_total
