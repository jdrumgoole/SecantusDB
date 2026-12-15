"""mongod's Windows service options (RM-10021): `--install`, `--reinstall`
and `--remove`, with `--serviceName` and the rest, on `secantusd-mdb` as on
mongod 8.2.11. Until 2026-12-15 they were refused as unknown arguments.

What a standard prompt can measure without registering a service, compared
case by case with mongod 8.2.11 (Windows 11 build 26300, 2026-12-15):

- `--install` with no log file: "--install has to be used with a log file
  for server output", exit 2 (and `--reinstall` under its own name);
- `--install` naming a relative store, log file or not: "dbPath requires an
  absolute file path with Windows services", exit 1 -- checked as the store
  is read, before the log file;
- `--remove` of a service that is not there: exit 20 (`ntServiceError`),
  whether the Service Control Manager refuses the connection (a standard
  prompt) or finds no such service (CI's elevated runner).

The full cycle -- install, `net start`, serve, remove -- registers a real
service, so it runs only on CI's disposable Windows runner:
`tests/test_rust_binary_smoke.py::test_mongods_install_flags_make_a_service`.

Windows only: mongod has these options on Windows alone.
"""

from __future__ import annotations

import json
import subprocess
import uuid
from pathlib import Path

import pytest

from tests.backlog.conftest import RS_BINARY, only_on
from tests.mongod_reference import MONGOD

WHY = "mongod's Windows Service Control Manager options exist on Windows alone"

INSTALL_NEEDS_A_LOG = "--install has to be used with a log file for server output"
REINSTALL_NEEDS_A_LOG = "--reinstall has to be used with a log file for server output"
ABSOLUTE_STORE = "dbPath requires an absolute file path with Windows services"


def _answer(argv: list[str]) -> tuple[int, str]:
    """The exit code, and the one refusal of those above the output names
    (`""` for neither). mongod writes its log as JSON lines; their messages
    are read whole, so a refusal is found in either server's output."""
    out = subprocess.run(argv, capture_output=True, text=True, timeout=120)
    words = []
    for line in (out.stdout + out.stderr).splitlines():
        try:
            entry = json.loads(line)
        except ValueError:
            words.append(line)
            continue
        words.append(str(entry.get("msg", "")))
        words.append(json.dumps(entry.get("attr", {})))
    text = "\n".join(words)
    named = [r for r in (INSTALL_NEEDS_A_LOG, REINSTALL_NEEDS_A_LOG, ABSOLUTE_STORE) if r in text]
    return out.returncode, named[0] if named else ""


def _both(tmp_path: Path, *words: str) -> tuple[tuple[int, str], tuple[int, str]]:
    assert MONGOD, "no mongod on PATH: the reference server is required"
    assert RS_BINARY.exists(), f"{RS_BINARY} is not built (./inv rust-binary-build)"
    m = [w.replace("{dir}", str(tmp_path / "m")) for w in words]
    r = [w.replace("{dir}", str(tmp_path / "r")) for w in words]
    (tmp_path / "m").mkdir(exist_ok=True)
    (tmp_path / "r").mkdir(exist_ok=True)
    return _answer([MONGOD, *m]), _answer([str(RS_BINARY), *r])


@pytest.mark.backlog_fixed("RM-10021")
@pytest.mark.parametrize(
    ("words", "refusal"),
    [
        (["--install"], (2, INSTALL_NEEDS_A_LOG)),
        (["--reinstall"], (2, REINSTALL_NEEDS_A_LOG)),
        (["--install", "--dbpath", "relative-store"], (1, ABSOLUTE_STORE)),
        (
            ["--install", "--logpath", "{dir}\\s.log", "--dbpath", "relative-store"],
            (1, ABSOLUTE_STORE),
        ),
    ],
    ids=["no-log", "reinstall-no-log", "relative-store", "relative-store-with-log"],
)
def test_an_install_is_refused_as_mongod_refuses_it(
    tmp_path: Path, words: list[str], refusal: tuple[int, str]
) -> None:
    """Refused before the Service Control Manager is reached, so nothing is
    registered on any machine. `--reinstall` without a log file names
    itself, not `--install`."""
    only_on("win32", why=WHY)
    want, got = _both(tmp_path, *words)
    assert want == refusal, "mongod's own answer moved: re-measure"
    assert got == want


@pytest.mark.backlog_fixed("RM-10021")
def test_removing_a_service_that_is_not_there_fails_as_mongods_does(tmp_path: Path) -> None:
    """A name no machine has: exit 20 whether the Service Control Manager
    refuses the connection (a standard prompt) or has no such service (an
    elevated one). Nothing is removed either way."""
    only_on("win32", why=WHY)
    name = f"secantus-gap-{uuid.uuid4().hex[:12]}"
    want, got = _both(tmp_path, "--remove", "--serviceName", name)
    assert want[0] == 20, "mongod's own answer moved: re-measure"
    assert got[0] == want[0]
