"""Keep reading a server subprocess's pipes once its banner has been read.

A test that starts a server with ``stdout=PIPE`` (or ``stderr=PIPE``) and reads
only the listening banner leaves the rest of the server's output in a pipe
nobody reads. The pipe holds 64 KiB on Linux and macOS and about 4 KiB on
Windows; once it fills, every server thread that writes a line blocks on the
write, so commands hang and so does shutdown. On Windows that failed
``test_rust_binary_smoke.py`` (2026-11-11: pymongo's monitor cancelled the
operations of a server stuck writing its log).

Call :func:`drain` right after the banner is read. A test that needs the
output itself reads it its own way (``test_rust_binary_smoke.py``'s
``_Drain``, ``test_crash_recovery.py``'s ``_StderrTail``).

The last :data:`TAIL_LINES` lines are kept, for :func:`crash_report` to quote
when the server died of a signal: a WiredTiger panic's message, and the error
before it that names the failing file, otherwise went nowhere (RP-1344).
"""

from __future__ import annotations

import collections
import os
import signal
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

#: The lines of a server's output :func:`drain` keeps, newest last.
TAIL_LINES = 200

#: The signals a server dies of when it crashes (a WiredTiger panic aborts),
#: as against one a test sends to stop or kill it.
_CRASH_SIGNALS = frozenset(
    getattr(signal, name)
    for name in ("SIGABRT", "SIGSEGV", "SIGBUS", "SIGILL", "SIGFPE")
    if hasattr(signal, name)
)

#: The exit codes a Windows process ends with when it crashes (NTSTATUS),
#: as against the 1 `Popen.kill()`'s TerminateProcess gives. The C
#: runtime's `abort()` -- a WiredTiger panic's end -- is a fail-fast there,
#: STATUS_STACK_BUFFER_OVERRUN (measured 2026-12-18, Windows 11).
_WINDOWS_CRASHES = {
    0xC0000409: "STATUS_STACK_BUFFER_OVERRUN (abort)",
    0xC0000005: "STATUS_ACCESS_VIOLATION",
    0xC00000FD: "STATUS_STACK_OVERFLOW",
    0xC000001D: "STATUS_ILLEGAL_INSTRUCTION",
    0xC0000094: "STATUS_INTEGER_DIVIDE_BY_ZERO",
    0x80000003: "STATUS_BREAKPOINT",
}


def crash_name(rc: int) -> str | None:
    """How a process that exited with ``rc`` died, when it crashed: the
    signal's name, or on Windows the crash's NTSTATUS name; ``None`` for
    an ordinary exit or a test's own stop or kill."""
    if sys.platform == "win32":
        return _WINDOWS_CRASHES.get(rc & 0xFFFFFFFF)
    return signal.Signals(-rc).name if -rc in _CRASH_SIGNALS else None


def drain(proc: subprocess.Popen) -> None:
    """Read everything ``proc`` writes to its piped stdout and stderr from
    now on, each on a daemon thread that ends at EOF, keeping the last
    :data:`TAIL_LINES` lines."""
    tail: collections.deque[str] = collections.deque(maxlen=TAIL_LINES)
    readers = [
        threading.Thread(target=_keep_tail, args=(pipe, tail), daemon=True)
        for pipe in (proc.stdout, proc.stderr)
        if pipe is not None
    ]
    proc.secantus_tail = tail  # type: ignore[attr-defined]
    proc.secantus_readers = readers  # type: ignore[attr-defined]
    for reader in readers:
        reader.start()


def _keep_tail(pipe: object, tail: collections.deque[str]) -> None:
    for line in pipe:  # type: ignore[attr-defined]
        tail.append(line if isinstance(line, str) else line.decode("utf-8", "replace"))


def crash_report(proc: subprocess.Popen, what: str) -> str | None:
    """When ``proc`` has already exited of a crash, a report naming how
    (:func:`crash_name`) with the last of its output (once :func:`drain` has
    read it to EOF); ``None`` when it is running or exited otherwise."""
    rc = proc.poll()
    name = None if rc is None else crash_name(rc)
    if name is None:
        return None
    # The readers end at EOF, which the exit has reached (unless a child of
    # the server still holds the pipe, hence the bound).
    for reader in getattr(proc, "secantus_readers", ()):
        reader.join(5)
    tail = "".join(getattr(proc, "secantus_tail", ())) or "(no output kept)\n"
    return f"{what} (pid {proc.pid}) died of {name} while in use; the last of its output:\n{tail}"


def stacks(proc: subprocess.Popen) -> str:
    """What each thread of a running ``proc`` is doing, for a server that
    missed its start deadline (RP-1136): call it before stopping the server,
    which is what loses the answer. macOS's ``sample`` only; elsewhere, or
    when ``proc`` has exited, it says so."""
    rc = proc.poll()
    if rc is not None:
        return f"(pid {proc.pid} had already exited, rc {rc})\n"
    if sys.platform != "darwin":
        return f"(pid {proc.pid} was still running; its stacks are not sampled here)\n"
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / "sample.txt"
        try:
            ran = subprocess.run(
                ["sample", str(proc.pid), "1", "-mayDie", "-file", str(out)],
                capture_output=True,
                text=True,
                timeout=60,
            )
        except (OSError, subprocess.TimeoutExpired) as e:
            return f"(pid {proc.pid} was still running; sampling it failed: {e})\n"
        if not out.exists():
            return f"(pid {proc.pid} was still running; no sample: {ran.stderr.strip()})\n"
        return out.read_text(errors="replace")


#: The watchdog that stops a server whose test process died without its
#: teardown (`tests/_mongod_watchdog.py`, RM-804's), and the ones running.
_WATCHDOG = Path(__file__).with_name("_mongod_watchdog.py")
_WATCHDOGS: list[subprocess.Popen[bytes]] = []


def watch_server(proc: subprocess.Popen, home: os.PathLike[str] | str | None) -> None:
    """Stop `proc` if this process dies first, and remove `home` too when it
    is under the temp directory (a store elsewhere, or `None`, is kept).

    Call it right after starting a server. A run that died without stopping
    its servers left them running, reparented to PID 1; the temp sweep then
    deleted the dead run's tree under them and they died of a WiredTiger
    panic: 23 of 24 `secantusd-pg` crash reports on one Mac (RP-1344).
    POSIX only, as the watchdog is.
    """
    if sys.platform == "win32":
        return
    temp = os.path.realpath(tempfile.gettempdir())
    store = "" if home is None else os.path.realpath(home)
    keep = home is None or store == temp or os.path.commonpath([temp, store]) != temp
    # A finished watchdog is reaped here, or a module of servers leaves one
    # zombie each.
    _WATCHDOGS[:] = [w for w in _WATCHDOGS if w.poll() is None]
    _WATCHDOGS.append(
        subprocess.Popen(
            [
                sys.executable,
                "-I",
                str(_WATCHDOG),
                str(os.getpid()),
                str(proc.pid),
                "-" if keep else store,
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
    )
