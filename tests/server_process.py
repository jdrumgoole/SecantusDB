"""Start, stop and restart a server binary the same way on every platform.

Three things differ on Windows, and a test that kills a server and restarts
it meets all three (tasks/plan-windows-mdb.md, Phases 2 and 3):

* **Stopping.** ``Popen.terminate()`` is ``TerminateProcess`` there: a hard
  kill, not a request, so a "clean" stop in a test was really a crash. The
  binaries install a console control handler (the ``ctrlc`` crate with
  ``termination``), so ``CTRL_BREAK_EVENT`` reaches the same shutdown path
  SIGTERM takes on Unix. A break goes to a process GROUP, hence
  :data:`SPAWN_KWARGS`: without ``CREATE_NEW_PROCESS_GROUP`` it would also hit
  the pytest process. :func:`stop` asks; only if the server does not exit in
  time is it killed, and that is reported, not hidden.
* **Killing.** ``Popen.kill()`` is SIGKILL on POSIX and ``TerminateProcess``
  on Windows: on both, no handler runs, nothing is flushed or checkpointed.
  That is the crash a durability test needs, on every platform.
* **Restarting after a kill.** Windows releases a terminated process's
  ``LockFileEx`` locks asynchronously ("the time it takes for the operating
  system to unlock these locks depends upon available system resources" --
  the ``LockFileEx`` documentation), so the first restart can find
  ``mongod.lock`` still held and refuse with mongod 8.2.11's DBPathInUse text.
  A real restart after a crash faces the same wait. :func:`retry_while_locked`
  retries ONLY that refusal, for a bounded time; any other failure to start is
  raised at once.
"""

from __future__ import annotations

import pathlib
import signal
import subprocess
import sys
import time
from collections.abc import Callable
from typing import TypeVar

WINDOWS = sys.platform == "win32"

#: Popen keyword arguments that let :func:`request_stop` reach the server.
SPAWN_KWARGS: dict[str, object] = (
    {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP} if WINDOWS else {}
)

#: mongod 8.2.11's DBPathInUse, as `secantus-storage`'s lockfile.rs words it.
_LOCK_HELD = (
    "Unable to lock the lock file:",
    "Another mongod instance is already running",
)

T = TypeVar("T")


class ServerDidNotStart(AssertionError):
    """The server exited, or never printed its banner; `output` is what it said."""

    def __init__(self, what: str, output: str) -> None:
        super().__init__(f"{what} did not start:\n{output}")
        self.output = output


def executable(path: pathlib.Path) -> pathlib.Path:
    """A cargo-built binary's path, with the ``.exe`` Windows gives it."""
    return path.with_suffix(".exe") if WINDOWS else path


def lock_held(output: str) -> bool:
    """`output` is the store refusing to open because its lock is held."""
    return all(part in output for part in _LOCK_HELD)


def retry_while_locked(start: Callable[[], T], *, timeout: float = 30.0) -> T:
    """Call `start` until it does not fail on a held store lock, for at most
    `timeout` seconds. See the module docstring for why a restart after a kill
    can meet one; any other failure is raised at once."""
    deadline = time.monotonic() + timeout
    while True:
        try:
            return start()
        except ServerDidNotStart as exc:  # noqa: PERF203 -- the retry is the point
            if not lock_held(exc.output) or time.monotonic() >= deadline:
                raise
            time.sleep(0.5)


def request_stop(proc: subprocess.Popen[str]) -> None:
    """Ask the server to shut down the way a user would, per platform."""
    proc.send_signal(signal.CTRL_BREAK_EVENT if WINDOWS else signal.SIGTERM)


def stop(proc: subprocess.Popen[str], *, timeout: float = 60.0) -> None:
    """Shut the server down cleanly; kill it, and say so, if it will not go."""
    if proc.poll() is not None:
        return
    request_stop(proc)
    try:
        proc.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=10)
        raise AssertionError(
            f"the server did not shut down within {timeout:.0f}s of being asked; killed"
        ) from None


_JOB: int | None = None


def kill_children_with_this_process() -> None:
    """On Windows, make every process this one starts die when it does.

    POSIX tests reap orphans with `tests/mongod_reference.py`'s watchdog. On
    Windows that watchdog is a no-op, on the theory that "its children die
    with the job" -- but nothing put them in one. A pytest worker that died
    or failed before its teardown left its `secantusd-mdb.exe` and reference
    `mongod.exe` running, holding their stores and ports: 8 of each outlived
    one failing run of `tests/backlog/test_rm_storage_model.py` on
    2026-12-11 by most of an hour.

    This puts the current process in a Job Object marked
    KILL_ON_JOB_CLOSE. Children join it as they start, and the job's one
    handle closes when this process exits, however it exits, so Windows ends
    them all. Idempotent; a no-op elsewhere. Failure raises: a run that
    cannot clean up after itself should say so.
    """
    global _JOB
    if not WINDOWS or _JOB is not None:
        return
    import ctypes
    from ctypes import wintypes

    class _IoCounters(ctypes.Structure):
        _fields_ = [
            (name, ctypes.c_ulonglong)
            for name in ("Read", "Write", "Other", "ReadBytes", "WriteBytes", "OtherBytes")
        ]

    class _Basic(ctypes.Structure):
        _fields_ = [
            ("PerProcessUserTimeLimit", ctypes.c_int64),
            ("PerJobUserTimeLimit", ctypes.c_int64),
            ("LimitFlags", wintypes.DWORD),
            ("MinimumWorkingSetSize", ctypes.c_size_t),
            ("MaximumWorkingSetSize", ctypes.c_size_t),
            ("ActiveProcessLimit", wintypes.DWORD),
            ("Affinity", ctypes.c_size_t),
            ("PriorityClass", wintypes.DWORD),
            ("SchedulingClass", wintypes.DWORD),
        ]

    class _Extended(ctypes.Structure):
        _fields_ = [
            ("BasicLimitInformation", _Basic),
            ("IoInfo", _IoCounters),
            ("ProcessMemoryLimit", ctypes.c_size_t),
            ("JobMemoryLimit", ctypes.c_size_t),
            ("PeakProcessMemoryUsed", ctypes.c_size_t),
            ("PeakJobMemoryUsed", ctypes.c_size_t),
        ]

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateJobObjectW.restype = wintypes.HANDLE
    kernel32.CreateJobObjectW.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR]
    kernel32.SetInformationJobObject.argtypes = [
        wintypes.HANDLE,
        ctypes.c_int,
        ctypes.c_void_p,
        wintypes.DWORD,
    ]
    kernel32.GetCurrentProcess.restype = wintypes.HANDLE
    kernel32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]

    job = kernel32.CreateJobObjectW(None, None)
    if not job:
        raise ctypes.WinError(ctypes.get_last_error())
    info = _Extended()
    info.BasicLimitInformation.LimitFlags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
    extended_limit_information = 9
    if not kernel32.SetInformationJobObject(
        job, extended_limit_information, ctypes.byref(info), ctypes.sizeof(info)
    ):
        raise ctypes.WinError(ctypes.get_last_error())
    if not kernel32.AssignProcessToJobObject(job, kernel32.GetCurrentProcess()):
        raise ctypes.WinError(ctypes.get_last_error())
    _JOB = job  # held, never closed: its closing at exit is the point
