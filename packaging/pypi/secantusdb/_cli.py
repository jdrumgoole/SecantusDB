"""Console scripts: hand the process over to the bundled binary."""

from __future__ import annotations

import os
import sys

from secantusdb._server import binary_path


def _exec(name: str) -> None:
    path = str(binary_path(name))
    if sys.platform == "win32":
        # Windows has no exec: `os.execv` starts a new process and ends this
        # one, so the shell would take the console back while the server
        # still writes to it. Run it as a child instead and exit with its
        # status. Ctrl+C and Ctrl+Break reach it in this console, where it
        # shuts down cleanly; this process ignores them and waits.
        import signal
        import subprocess

        signal.signal(signal.SIGINT, signal.SIG_IGN)
        signal.signal(signal.SIGBREAK, signal.SIG_IGN)
        sys.exit(subprocess.call([path, *sys.argv[1:]]))
    os.execv(path, [path, *sys.argv[1:]])


def mongodb() -> None:
    _exec("secantusd-mdb")


def postgres() -> None:
    _exec("secantusd-pg")


def mongodb_admin() -> None:
    _exec("secantus-mdb-admin")
