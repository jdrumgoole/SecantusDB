"""CI's ``apt-install`` action moves aside the apt sources no job needs (RM-835).

``packages.microsoft.com`` ships on the runner image and at times answers 403
to every attempt, which failed ``apt-get update`` and so the job. The tests
run the action's own script on a directory of source files.
"""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

import pytest

pytestmark = pytest.mark.skipif(
    sys.platform == "win32", reason="apt and the script's bash are Linux-runner tools"
)

ACTION = Path(__file__).resolve().parents[1] / ".github" / "actions" / "apt-install"
SCRIPT = ACTION / "disable-unused-sources.sh"

MICROSOFT_LIST = (
    "deb [arch=amd64 signed-by=/usr/share/keyrings/microsoft-prod.gpg] "
    "https://packages.microsoft.com/ubuntu/26.04/prod resolute main\n"
)
MICROSOFT_DEB822 = (
    "Types: deb\n"
    "URIs: https://packages.microsoft.com/ubuntu/26.04/prod\n"
    "Suites: resolute\n"
    "Components: main\n"
    "Signed-By: /usr/share/keyrings/microsoft-prod.gpg\n"
)
MONGODB = (
    "deb [signed-by=/usr/share/keyrings/mongodb-server.gpg] "
    "https://repo.mongodb.org/apt/ubuntu noble/mongodb-org/8.2 multiverse\n"
)
UBUNTU = (
    "# not https://packages.microsoft.com/ubuntu\n"
    "Types: deb\n"
    "URIs: mirror+file:/etc/apt/apt-mirrors.txt\n"
    "Suites: resolute\n"
    "Components: main universe\n"
)


def _run(directory: Path) -> str:
    done = subprocess.run(
        ["bash", str(SCRIPT), str(directory)], capture_output=True, text=True, timeout=30
    )
    assert done.returncode == 0, done.stderr
    return done.stdout


def _names(directory: Path) -> list[str]:
    return sorted(path.name for path in directory.iterdir())


def test_only_the_microsoft_sources_are_disabled(tmp_path: Path) -> None:
    (tmp_path / "microsoft-prod.list").write_text(MICROSOFT_LIST)
    (tmp_path / "microsoft-prod.sources").write_text(MICROSOFT_DEB822)
    (tmp_path / "mongodb-org-8.2.list").write_text(MONGODB)
    (tmp_path / "ubuntu.sources").write_text(UBUNTU)

    _run(tmp_path)

    expected = [
        "microsoft-prod.list.disabled",
        "microsoft-prod.sources.disabled",
        "mongodb-org-8.2.list",
        "ubuntu.sources",
    ]
    assert _names(tmp_path) == expected
    # A job may use the action more than once.
    assert _run(tmp_path) == ""
    assert _names(tmp_path) == expected


def test_a_file_that_also_names_a_needed_source_is_kept(tmp_path: Path) -> None:
    (tmp_path / "mixed.list").write_text(MICROSOFT_LIST + MONGODB)
    (tmp_path / "mixed.sources").write_text(MICROSOFT_DEB822 + "\n" + UBUNTU)

    out = _run(tmp_path)

    assert _names(tmp_path) == ["mixed.list", "mixed.sources"]
    assert out.count("also names another repository") == 2


def test_no_sources_is_not_an_error(tmp_path: Path) -> None:
    assert _run(tmp_path) == ""
    assert _run(tmp_path / "absent") == ""


def test_the_action_disables_the_sources_before_its_first_update() -> None:
    action = (ACTION / "action.yml").read_text()
    call = action.index('"${GITHUB_ACTION_PATH}/disable-unused-sources.sh" || exit 1')
    assert call < action.index('apt-get "${apt_opts[@]}" update')
    assert SCRIPT.stat().st_mode & 0o111
