"""scripts/wait_ci.sh judges a PR's CI before the batch lander merges it.

A job that never starts leaves no check run, so the check runs alone can
read green while the workflow run failed: PR #2563's Tests run created 3 of
its 8 jobs during a GitHub Actions incident (2026-11-09), concluded
`failure`, and was merged on "all 6 checks passed". These run the script
against a stand-in `gh` that answers from fixed JSON through real `jq`
(on PATH on macOS and the CI runners).
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
SHA = "2702bbc3" + "0" * 32

FAKE_GH = r"""#!PYTHON
import json, subprocess, sys
from pathlib import Path
data = json.loads(Path(__file__).with_name("gh.json").read_text())
args = sys.argv[1:]
for n, (text, times) in enumerate(data["fail"]):
    count = Path(__file__).with_name(f"failed-{n}")
    seen = len(count.read_text()) if count.exists() else 0
    if text in " ".join(args) and seen < times:
        count.write_text("x" * (seen + 1))
        sys.stdout.write(data["body"])
        sys.exit("net/http: TLS handshake timeout")
if args[:2] == ["repo", "view"]:
    print("o/r"); sys.exit(0)
if args[:2] == ["pr", "view"]:
    field = args[args.index("--json") + 1]
    print(data["pr"][field]); sys.exit(0)
if args[0] == "api":
    path = args[1]
    jq = args[args.index("--jq") + 1]
    key = "runs" if "/actions/runs" in path else "checks" if "/check-runs" in path else "pull"
    doc = data[key]
    early = Path(__file__).with_name("early")
    if key == "checks" and data.get("early") and not early.exists():
        early.write_text("")  # the first poll sees only the checks registered so far
        doc = {"total_count": data["early"], "check_runs": doc["check_runs"][: data["early"]]}
    doc = json.dumps(doc)
    out = subprocess.run(["jq", "-r", jq], input=doc, capture_output=True, text=True)
    sys.stdout.write(out.stdout); sys.exit(out.returncode)
sys.exit(f"unexpected gh call: {args}")
"""

# gh prints an HTTP error's body on stdout, and nothing for a network error.
HTTP_BODY = '{"message": "upstream error"}\n'


def _run(
    tmp_path: Path,
    checks: list[dict],
    runs: list[dict],
    early: int = 0,
    fail: tuple[tuple[str, int], ...] = (),
    minutes: str = "1",
    body: str = HTTP_BODY,
) -> subprocess.CompletedProcess[str]:
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    gh = bin_dir / "gh"
    gh.write_text(FAKE_GH.replace("PYTHON", sys.executable))
    gh.chmod(0o755)
    (bin_dir / "gh.json").write_text(
        json.dumps(
            {
                "pr": {"headRefOid": SHA, "headRefName": "rm-batch-ci"},
                "checks": {"total_count": len(checks), "check_runs": checks},
                "runs": {"workflow_runs": runs},
                "pull": {"mergeable_state": "clean"},
                "early": early,
                "fail": fail,
                "body": body,
            }
        )
    )
    env = dict(
        os.environ,
        PATH=f"{bin_dir}{os.pathsep}{os.environ['PATH']}",
        SECANTUS_GH_RETRY_DELAY="0",
    )
    return subprocess.run(
        ["bash", str(ROOT / "scripts/wait_ci.sh"), "2563", minutes, SHA[:8]],
        capture_output=True,
        text=True,
        env=env,
        timeout=60,
        cwd=ROOT,
    )


def _check(name: str, conclusion: str = "success") -> dict:
    return {"name": name, "status": "completed", "conclusion": conclusion}


def _run_of(name: str, conclusion: str, branch: str = "rm-batch-ci") -> dict:
    return {"name": name, "status": "completed", "conclusion": conclusion, "head_branch": branch}


CHECKS = [_check(n) for n in ("test", "rust-storage", "storage-engine", "docs", "package")]


def test_a_failed_workflow_run_whose_jobs_never_started_is_red(tmp_path: Path) -> None:
    proc = _run(tmp_path, CHECKS, [_run_of("Tests", "failure"), _run_of("Docs", "success")])
    assert proc.returncode == 1, proc.stdout + proc.stderr
    assert "Tests: failure" in proc.stdout


def test_passing_checks_and_runs_are_green(tmp_path: Path) -> None:
    proc = _run(tmp_path, CHECKS, [_run_of("Tests", "success"), _run_of("Docs", "success")])
    assert proc.returncode == 0, proc.stdout + proc.stderr
    assert f"GREEN: all {len(CHECKS)} checks passed" in proc.stdout


def test_another_branchs_run_of_the_same_commit_is_not_this_prs(tmp_path: Path) -> None:
    runs = [_run_of("Tests", "success"), _run_of("Tests", "failure", branch="other")]
    proc = _run(tmp_path, CHECKS, runs)
    assert proc.returncode == 0, proc.stdout + proc.stderr


def test_a_failed_check_is_red(tmp_path: Path) -> None:
    checks = [*CHECKS, _check("rust", "failure")]
    proc = _run(tmp_path, checks, [_run_of("Tests", "failure")])
    assert proc.returncode == 1
    assert "check(s) did not pass" in proc.stdout


def test_green_counts_the_checks_registered_after_the_first_poll(tmp_path: Path) -> None:
    proc = _run(tmp_path, CHECKS, [_run_of("Tests", "success")], early=2)
    assert proc.returncode == 0, proc.stdout + proc.stderr
    assert f"GREEN: all {len(CHECKS)} checks passed" in proc.stdout, proc.stdout


# One distinguishing piece of each `gh` call the script needs an answer from.
# The last three decide the verdict: their failure once read as an empty
# answer, which is "nothing bad", so GREEN.
NEEDED_CALLS = (
    "repo view",
    "headRefOid",
    "headRefName",
    "--jq .total_count",
    "[.check_runs[] | select(.conclusion",
    "\\(.name): \\(.conclusion)",
)


@pytest.mark.parametrize("call", NEEDED_CALLS)
def test_a_gh_call_that_fails_once_is_retried(tmp_path: Path, call: str) -> None:
    """RM-825: one TLS handshake timeout stopped PR #3048's landing."""
    proc = _run(tmp_path, CHECKS, [_run_of("Tests", "success")], fail=((call, 1),))
    assert (tmp_path / "bin/failed-0").exists(), "the call was never made"
    assert proc.returncode == 0, proc.stdout + proc.stderr
    assert f"GREEN: all {len(CHECKS)} checks passed" in proc.stdout


@pytest.mark.parametrize("body", [HTTP_BODY, ""], ids=["http", "network"])
@pytest.mark.parametrize("call", NEEDED_CALLS)
def test_a_gh_call_that_keeps_failing_is_a_tool_failure(
    tmp_path: Path, call: str, body: str
) -> None:
    """RM-825: neither a verdict nor a timeout, so its own exit code. A network
    error on the last call read a failed workflow run as GREEN."""
    checks = [*CHECKS, _check("rust", "failure")] if "check_runs" in call else CHECKS
    proc = _run(tmp_path, checks, [_run_of("Tests", "failure")], fail=((call, 99),), body=body)
    assert proc.returncode == 5, proc.stdout + proc.stderr
    assert "TOOL FAILURE" in proc.stdout
    assert "TLS handshake timeout" in proc.stderr
    assert "RED" not in proc.stdout and "GREEN" not in proc.stdout


def test_polls_failing_at_the_deadline_are_a_tool_failure(tmp_path: Path) -> None:
    """RM-825: a deadline reached without an answer is not "still running"."""
    proc = _run(tmp_path, CHECKS, [], fail=(("check-runs", 99),), minutes="0")
    assert proc.returncode == 5, proc.stdout + proc.stderr
    assert "TIMEOUT" not in proc.stdout


def test_run_polls_failing_at_the_deadline_are_a_tool_failure(tmp_path: Path) -> None:
    proc = _run(tmp_path, CHECKS, [], fail=(("actions/runs", 99),), minutes="0")
    assert proc.returncode == 5, proc.stdout + proc.stderr
    assert "TIMEOUT" not in proc.stdout


def _land(
    tmp_path: Path, wait_rc: int, pr_checks: str = "echo test"
) -> subprocess.CompletedProcess[str]:
    """Run land_batch.sh with stand-ins for git, gh and wait_ci.sh."""
    scripts = tmp_path / "scripts"
    bin_dir = tmp_path / "bin"
    scripts.mkdir()
    bin_dir.mkdir()
    shutil.copy(ROOT / "scripts/land_batch.sh", scripts)
    if (ROOT / "scripts/gh_retry.sh").exists():
        shutil.copy(ROOT / "scripts/gh_retry.sh", scripts)
    stubs = {
        scripts / "wait_ci.sh": f"exit {wait_rc}",
        bin_dir / "caffeinate": "exit 0",
        bin_dir / "git": f'case "$1" in rev-list) echo 1;; rev-parse) echo {SHA};; esac',
        bin_dir / "gh": f"""case "$*" in
"repo view"*) echo o/r;;
"pr list"*) echo 3048;;
"pr view"*headRefOid*) echo {SHA};;
"pr checks"*) {pr_checks};;
*) echo "unexpected gh call: $*"; exit 9;;
esac""",
    }
    for path, body in stubs.items():
        path.write_text(f"#!/usr/bin/env bash\n{body}\n")
        path.chmod(0o755)
    env = dict(
        os.environ,
        PATH=f"{bin_dir}{os.pathsep}{os.environ['PATH']}",
        SECANTUS_GH_RETRY_DELAY="0",
    )
    return subprocess.run(
        ["bash", str(scripts / "land_batch.sh"), "rm-batch"],
        capture_output=True,
        text=True,
        env=env,
        timeout=60,
    )


@pytest.mark.parametrize(
    ("wait_rc", "land_rc", "says"),
    [
        (1, 1, "RED on PR #3048"),
        (2, 3, "NO VERDICT on PR #3048"),
        (3, 3, "NO VERDICT on PR #3048"),
        (5, 5, "TOOL FAILURE on PR #3048"),
    ],
)
def test_the_lander_calls_only_a_failed_check_red(
    tmp_path: Path, wait_rc: int, land_rc: int, says: str
) -> None:
    """RM-825: the lander reported a network error as RED and said to bisect."""
    proc = _land(tmp_path, wait_rc)
    assert proc.returncode == land_rc, proc.stdout + proc.stderr
    assert says in proc.stdout
    assert ("bisect" in proc.stdout) == (wait_rc == 1)
    assert "unexpected gh call" not in proc.stdout


def test_the_lander_does_not_read_a_failed_pr_checks_as_passed(tmp_path: Path) -> None:
    proc = _land(tmp_path, 1, pr_checks="echo 'TLS handshake timeout' >&2; exit 1")
    assert proc.returncode == 5, proc.stdout + proc.stderr
    assert "all passed" not in proc.stdout
