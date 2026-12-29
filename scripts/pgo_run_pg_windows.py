"""Stage 2 of the Windows `secantusd-pg` release build: run the instrumented
binary, drive `bench/pgo_workload_pg.py` against it, stop it cleanly.

    python scripts/pgo_run_pg_windows.py <secantusd-pg.exe> <store dir> <server log>

Called by `scripts/build_pg_release.sh` for `*-windows-msvc` only. It exists
because a shell cannot stop this server on Windows: `kill` from Git Bash is
`TerminateProcess`, which runs no exit code, so the server neither closes
WiredTiger nor writes its profile. The server stops on a console control
event, and CTRL_BREAK reaches a child only when the child leads its own
process group, which is what this does (as `tests/test_rust_pg_binary_smoke.py`
and the wheel's `PostgresServer` do).

Exit status 0 only when the workload ran and the server then exited 0.
"""

from __future__ import annotations

import re
import signal
import subprocess
import sys
import time

_BANNER = re.compile(r"secantusd-pg listening on ([0-9.]+):(\d+)")


def main() -> int:
    if len(sys.argv) != 4:
        raise SystemExit(__doc__)
    binary, store, log_path = sys.argv[1:]
    with open(log_path, "w", encoding="utf-8") as log:
        server = subprocess.Popen(
            [binary, store, "127.0.0.1:0"],
            stdout=log,
            stderr=subprocess.STDOUT,
            creationflags=subprocess.CREATE_NEW_PROCESS_GROUP,
        )
    try:
        address = None
        deadline = time.monotonic() + 60
        while address is None and time.monotonic() < deadline:
            if server.poll() is not None:
                break
            with open(log_path, encoding="utf-8", errors="replace") as log:
                address = _BANNER.search(log.read())
            if address is None:
                time.sleep(0.5)
        if address is None:
            print("error: the instrumented binary never printed a listening address")
            return 1
        host, port = address.groups()
        dsn = f"host={host} port={port} dbname=postgres user=postgres sslmode=disable"
        workload = subprocess.run([sys.executable, "-m", "bench.pgo_workload_pg", "--dsn", dsn])
        if workload.returncode != 0:
            print(f"error: the workload exited with status {workload.returncode}")
            return 1
        server.send_signal(signal.CTRL_BREAK_EVENT)
        # The profile is written as the server stops, so its exit is waited
        # for and its status checked: a crash would leave a partial profile.
        status = server.wait(timeout=300)
        if status != 0:
            print(f"error: the instrumented binary exited with status {status}")
            return 1
        return 0
    finally:
        if server.poll() is None:
            server.kill()
            server.wait(timeout=30)


if __name__ == "__main__":
    sys.exit(main())
