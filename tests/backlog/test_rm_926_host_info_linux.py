"""`hostInfo` on Linux, compared with the mongod 8.2.11 on the same machine
(measured 2026-11-30, Ubuntu 24.04 x86_64)."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import only_on

WHY = "mongod collects hostInfo from other sources elsewhere"

#: `/proc/diskstats` columns, read when each server starts.
COUNTERS = {
    "reads",
    "readsMerged",
    "readsSectors",
    "readsMs",
    "writes",
    "writesMerged",
    "writesSectors",
    "writesMs",
    "ioInProgress",
    "ioMs",
    "ioMsWeighted",
    "discards",
    "discardsMerged",
    "discardsSectors",
    "discardsMs",
    "flushes",
    "flushesMs",
}


def _typed(doc: dict, skip: tuple = ()) -> list:
    return [(k, type(v).__name__, v) for k, v in doc.items() if k not in skip]


#: A `/proc/self/mountinfo` line's fields.
MOUNT = {
    "mountId",
    "parentId",
    "major",
    "minor",
    "root",
    "mountPoint",
    "options",
    "fields",
    "type",
    "source",
    "superOpt",
}


def _mounts(extra: dict) -> list:
    """Each entry in order, its disk counters as their types. mongod adds one
    mount for a line its pattern rejects, whose numbers it never set (a
    `mountId` that changes with every start) and whose strings are empty; it
    is left out here by decision (Joe, 2026-11-30).

    Only the mount: its unset device is N:0, N the number of digits in
    `/proc/diskstats`' last field, so it can be a disk's. At seven digits it
    is 7:0, and mongod's entry holds `loop0`'s counters too (measured
    2026-12-01, 8.2.11, 1 to 8 digits). Those are kept and compared."""
    entries = []
    for entry in extra["mountInfo"]:
        if entry.get("mountPoint") == "":
            entry = {k: v for k, v in entry.items() if k not in MOUNT}
        if entry:
            entries.append(
                [(k, type(v).__name__, None if k in COUNTERS else v) for k, v in entry.items()]
            )
    return entries


@pytest.mark.backlog_fixed("RM-926")
def test_extra_is_mongods(rust_mongo: Any, mongod: Any) -> None:
    """`extra` has mongod's fields, in its order, with its types and values.
    The processor's clock speed moves between two reads, so only its type
    is compared."""
    only_on("linux", why=WHY)
    want = mongod.admin.command("hostInfo")["extra"]
    got = rust_mongo.admin.command("hostInfo")["extra"]
    assert list(got) == list(want)
    moving = ("mountInfo", "cpuFrequencyMHz")
    assert _typed(got, moving) == _typed(want, moving)
    assert type(got["cpuFrequencyMHz"]) is type(want["cpuFrequencyMHz"])
    assert _mounts(want)
    assert _mounts(got) == _mounts(want)


@pytest.mark.backlog_fixed("RM-945")
def test_the_os_is_named_from_the_lsb_file(rust_mongo: Any, mongod: Any) -> None:
    """Ubuntu 24.04 is `{name: "Ubuntu", version: "24.04"}`, not
    `os-release`'s `PRETTY_NAME` and the kernel's release."""
    only_on("linux", why=WHY)
    want = mongod.admin.command("hostInfo")["os"]
    got = rust_mongo.admin.command("hostInfo")["os"]
    assert _typed(got) == _typed(want)


@pytest.mark.backlog_fixed("RM-946")
def test_the_memory_limit_is_mongods(rust_mongo: Any, mongod: Any) -> None:
    """`memLimitMB` is the cgroup's limit when that is below the machine's
    memory. Where no limit is set the two are equal; the unit test
    `the_memory_limit_is_the_cgroups_when_lower` has the limited cases."""
    only_on("linux", why=WHY)
    want = mongod.admin.command("hostInfo")["system"]
    got = rust_mongo.admin.command("hostInfo")["system"]
    for key in ("memSizeMB", "memLimitMB"):
        assert (type(got[key]), got[key]) == (type(want[key]), want[key])
