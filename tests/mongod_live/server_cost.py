"""What an operation costs a server: its own CPU time, not the clock's.

A test that compares two sizes of one operation fails by the wall clock when
other tests take the machine's cores during the larger one: on 2026-12-30 CI
read 8.8, 9.0 and 10.9 times for four times the work. On such a runner that
work costs this server 5.0 times the CPU time alone and 4.2 times beside eight
busy processes, which made the same command take three times as long.
"""

from __future__ import annotations

import os
import subprocess
import sys
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any, NamedTuple

#: CPU time is counted in hundredths of a second, so a cost can be read as
#: less than it was by this much.
TICK = 0.01


class Cost(NamedTuple):
    cpu: float
    wall: float

    def __str__(self) -> str:
        return f"{self.cpu:.2f} s of CPU time in {self.wall:.2f} s"


def _cpu_seconds(pid: int) -> float:
    if sys.platform.startswith("linux"):
        # utime and stime, the 14th and 15th fields; the parenthesised name
        # before them may hold spaces. (`ps` counts whole seconds here.)
        fields = Path(f"/proc/{pid}/stat").read_text().rpartition(") ")[2].split()
        return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")
    out = subprocess.check_output(["ps", "-o", "time=", "-p", str(pid)], text=True)
    seconds = 0.0
    for part in out.strip().replace("-", ":").split(":"):
        seconds = seconds * 60 + float(part)
    return seconds


def cost(client: Any, run: Callable[[], Any], runs: int = 3) -> Cost:
    """The least CPU time of `runs` runs. The server must be the test's own."""
    pid = int(client.admin.command("serverStatus")["pid"])
    costs = []
    for _ in range(runs):
        cpu, wall = _cpu_seconds(pid), time.monotonic()
        run()
        costs.append(Cost(_cpu_seconds(pid) - cpu, time.monotonic() - wall))
    return min(costs)
