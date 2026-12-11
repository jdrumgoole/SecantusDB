"""A process a test starts does not outlive the test process (Windows).

`tests/conftest.py` puts every pytest process in a kill-on-close Job Object
(`server_process.kill_children_with_this_process`). Without it, a pytest
worker that died, or a test that failed before its teardown, left its
`secantusd-mdb.exe` and reference `mongod.exe` running: 8 of each outlived
one failing run on 2026-12-11.

This hard-kills a Python process that has started a child, and checks the
child goes too. A control run without the Job Object shows that the child
otherwise survives, so a pass here is the job's doing.

Windows only: on POSIX the same guarantee comes from
`tests/mongod_reference.py`'s watchdog (RM-804), a different mechanism with
its own tests; this file does not cover it.
"""

from __future__ import annotations

import pathlib
import subprocess
import sys
import time

import pytest

pytestmark = pytest.mark.skipif(
    sys.platform != "win32", reason="the Windows Job Object; POSIX uses the RM-804 watchdog"
)

_TESTS = pathlib.Path(__file__).resolve().parent

#: The parent: optionally joins a kill-on-close job, starts a long-lived
#: child, prints its pid, then waits to be killed.
_PARENT = """
import subprocess, sys, time
sys.path.insert(0, sys.argv[1])
if sys.argv[2] == "job":
    from server_process import kill_children_with_this_process
    kill_children_with_this_process()
child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(600)"])
print(child.pid, flush=True)
time.sleep(600)
"""


def _alive(pid: int) -> bool:
    """Whether `pid` is still running. Not `os.kill(pid, 0)`: on Windows that
    is TerminateProcess with exit code 0."""
    import ctypes
    from ctypes import wintypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.OpenProcess.restype = wintypes.HANDLE
    kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    handle = kernel32.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
    if not handle:
        return False
    try:
        code = wintypes.DWORD()
        kernel32.GetExitCodeProcess(handle, ctypes.byref(code))
        return code.value == 259  # STILL_ACTIVE
    finally:
        kernel32.CloseHandle(handle)


def _child_after_parent_killed(mode: str) -> tuple[int, bool]:
    parent = subprocess.Popen(
        [sys.executable, "-c", _PARENT, str(_TESTS), mode],
        stdout=subprocess.PIPE,
        text=True,
    )
    try:
        assert parent.stdout is not None
        child = int(parent.stdout.readline())
        assert _alive(child)
    finally:
        parent.kill()  # TerminateProcess: no handler, no teardown
        parent.wait(timeout=10)
    deadline = time.monotonic() + 10
    while _alive(child) and time.monotonic() < deadline:
        time.sleep(0.1)
    return child, _alive(child)


def test_a_child_dies_with_its_killed_parent() -> None:
    child, alive = _child_after_parent_killed("job")
    assert not alive, f"child {child} outlived its killed parent despite the job"


def test_without_the_job_a_child_outlives_its_killed_parent() -> None:
    """The control: what the job prevents does happen without it. Run inside
    this test's own job, so the orphan is cleaned up when pytest exits; it is
    also stopped here."""
    child, alive = _child_after_parent_killed("none")
    try:
        assert alive, "the child died without the job: the test above proves nothing"
    finally:
        if alive:
            subprocess.run(["taskkill", "/F", "/PID", str(child)], capture_output=True, check=False)
