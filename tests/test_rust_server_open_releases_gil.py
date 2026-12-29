"""Opening an in-process server lets other Python threads run.

Opening a store waits on the disk, for seconds when many are opened or closed
at once. The constructors held the interpreter lock throughout, so no other
Python thread ran, a client of another server in the same process included:
`invoke rust-stress` saw a healthy server miss pymongo's 5-second server
selection that way (2026-12-29).

The certificate (`RustServer`) or the HBA file (`PgServer`) is a named pipe
here, whose read ends only when another Python thread writes to it: with the
lock held, that thread never runs and the constructor never returns. No test
depends on how long anything takes.
"""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

import pytest

pytest.importorskip("_secantus_server")

_OPEN = """
import os, sys, threading
import _secantus_server as s
kind, store, pipe, other = sys.argv[1:]
os.mkfifo(pipe)
open(other, "w").close()

def fill():
    with open(pipe, "w") as f:
        f.write("not a line either can use\\n")

threading.Thread(target=fill, daemon=True).start()
try:
    if kind == "RustServer":
        s.RustServer(store, 0, tls_cert_file=pipe, tls_key_file=other)
    else:
        s.PgServer(store, 0, hba_file=pipe)
except RuntimeError as e:
    print("refused:", e)
"""


@pytest.mark.skipif(sys.platform == "win32", reason="Windows has no os.mkfifo")
@pytest.mark.parametrize("kind", ["RustServer", "PgServer"])
def test_another_thread_runs_while_a_server_opens(tmp_path: Path, kind: str) -> None:
    import _secantus_server

    if not hasattr(_secantus_server, kind):
        pytest.skip(f"this build has no {kind}")
    args = [str(tmp_path / name) for name in ("store", "pipe", "other")]
    # A subprocess, since a constructor that holds the lock cannot be stopped.
    done = subprocess.run(
        [sys.executable, "-c", _OPEN, kind, *args],
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert done.returncode == 0, done.stderr
    assert done.stdout.startswith("refused:"), done.stdout
