"""`psycopg_validation.check_run`: a truncated gauge run is a failure, and a
TLS run is held to the plain one."""

from __future__ import annotations

import json
from pathlib import Path

import pytest
from psycopg_validation import check_run


def _report(path: Path, outcomes: dict[str, str], *, collected: int | None = None) -> Path:
    tests = [{"nodeid": n, "outcome": o} for n, o in outcomes.items()]
    summary = {"collected": len(tests) if collected is None else collected, "deselected": 0}
    path.write_text(json.dumps({"summary": summary, "tests": tests}))
    return path


def test_a_complete_run_passes_even_with_failing_tests(tmp_path: Path) -> None:
    raw = _report(tmp_path / "a.json", {"t::a": "passed", "t::b": "failed"})
    assert check_run.main([str(raw)]) == 0


def test_a_missing_report_is_a_truncated_run(tmp_path: Path) -> None:
    assert check_run.main([str(tmp_path / "absent.json")]) == 1


def test_fewer_outcomes_than_started_is_a_truncated_run(tmp_path: Path) -> None:
    raw = _report(tmp_path / "a.json", {"t::a": "passed"}, collected=3)
    with pytest.raises(check_run.Truncated, match="started 3 tests, 1 reported"):
        check_run.load(raw)
    assert check_run.main([str(raw)]) == 1


def test_a_run_that_started_nothing_is_not_a_pass(tmp_path: Path) -> None:
    assert check_run.main([str(_report(tmp_path / "a.json", {}))]) == 1


def test_deselected_tests_are_not_counted_as_started(tmp_path: Path) -> None:
    raw = tmp_path / "a.json"
    raw.write_text(
        json.dumps(
            {
                "summary": {"collected": 3, "deselected": 2},
                "tests": [{"nodeid": "t::a", "outcome": "passed"}],
            }
        )
    )
    assert check_run.main([str(raw)]) == 0


def test_a_failure_over_tls_only_fails_the_comparison(tmp_path: Path) -> None:
    plain = _report(tmp_path / "p.json", {"t::a": "passed", "t::b": "failed"})
    same = _report(tmp_path / "s.json", {"t::a": "passed", "t::b": "failed"})
    worse = _report(tmp_path / "w.json", {"t::a": "error", "t::b": "failed"})
    assert check_run.main([str(plain), "--tls", str(same)]) == 0
    assert check_run.main([str(plain), "--tls", str(worse)]) == 1
    assert check_run.tls_only_failures(check_run.load(plain), check_run.load(worse)) == ["t::a"]


def test_the_two_runs_must_have_run_the_same_tests(tmp_path: Path) -> None:
    plain = _report(tmp_path / "p.json", {"t::a": "passed", "t::b": "passed"})
    tls = _report(tmp_path / "t.json", {"t::a": "passed", "t::c": "passed"})
    assert check_run.main([str(plain), "--tls", str(tls)]) == 1


def test_a_truncated_tls_run_fails_the_comparison(tmp_path: Path) -> None:
    plain = _report(tmp_path / "p.json", {"t::a": "passed"})
    assert check_run.main([str(plain), "--tls", str(tmp_path / "absent.json")]) == 1


def test_a_shared_runner_does_not_hold_a_timing_test_to_the_comparison(tmp_path: Path) -> None:
    """The tests a hosted runner fails by itself are printed, and do not fail
    the lane; without the flag they count like any other."""
    notify = "tests/test_notify.py::test_notify_query_notify[callback-client]"
    leak = "tests/test_cursor_async.py::test_leak[asyncio-tuple_row-one-0-t]"
    plain = _report(tmp_path / "p.json", {notify: "passed", leak: "passed", "t::a": "passed"})
    noisy = _report(tmp_path / "n.json", {notify: "failed", leak: "failed", "t::a": "passed"})
    assert check_run.main([str(plain), "--tls", str(noisy)]) == 1
    assert check_run.main([str(plain), "--tls", str(noisy), "--shared-runner"]) == 0


def test_a_shared_runner_still_fails_on_any_other_test(tmp_path: Path) -> None:
    notify = "tests/test_notify.py::test_notify"
    plain = _report(tmp_path / "p.json", {notify: "passed", "t::a": "passed"})
    broken = _report(tmp_path / "b.json", {notify: "failed", "t::a": "failed"})
    assert check_run.main([str(plain), "--tls", str(broken), "--shared-runner"]) == 1
    assert check_run.noise_reason("t::a") is None
    assert check_run.noise_reason(notify) is not None


def test_a_truncated_run_fails_on_a_shared_runner_too(tmp_path: Path) -> None:
    plain = _report(tmp_path / "p.json", {"t::a": "passed"})
    absent = str(tmp_path / "absent.json")
    assert check_run.main([str(plain), "--tls", absent, "--shared-runner"]) == 1


def test_a_test_that_passes_when_run_again_does_not_fail_the_comparison(tmp_path: Path) -> None:
    """Failing over TLS once is not failing over TLS: the test is run again,
    and only one that fails again, or was not run again, counts."""
    eintr = "tests/test_concurrency_async.py::test_eintr[ITIMER_REAL-SIGALRM]"
    plain = _report(tmp_path / "p.json", {eintr: "passed", "t::a": "passed", "t::b": "passed"})
    tls = _report(tmp_path / "t.json", {eintr: "failed", "t::a": "failed", "t::b": "passed"})
    held = tmp_path / "held.txt"
    assert check_run.main([str(plain), "--tls", str(tls), "--write-held", str(held)]) == 0
    assert held.read_text().splitlines() == ["t::a", eintr]

    both_pass = _report(tmp_path / "r1.json", {eintr: "passed", "t::a": "passed"})
    one_fails = _report(tmp_path / "r2.json", {eintr: "passed", "t::a": "failed"})
    one_missing = _report(tmp_path / "r3.json", {eintr: "passed"})
    assert check_run.main([str(plain), "--tls", str(tls), "--rerun", str(both_pass)]) == 0
    assert check_run.main([str(plain), "--tls", str(tls), "--rerun", str(one_fails)]) == 1
    assert check_run.main([str(plain), "--tls", str(tls), "--rerun", str(one_missing)]) == 1
    # No second run at all: every one of them still counts.
    assert check_run.main([str(plain), "--tls", str(tls), "--rerun", str(tmp_path / "no")]) == 1
    assert check_run.main([str(plain), "--tls", str(tls)]) == 1


def test_nothing_to_run_again_needs_no_second_report(tmp_path: Path) -> None:
    plain = _report(tmp_path / "p.json", {"t::a": "passed", "t::b": "failed"})
    tls = _report(tmp_path / "t.json", {"t::a": "passed", "t::b": "failed"})
    held = tmp_path / "held.txt"
    assert check_run.main([str(plain), "--tls", str(tls), "--write-held", str(held)]) == 0
    assert held.read_text() == ""
    assert check_run.main([str(plain), "--tls", str(tls), "--rerun", str(tmp_path / "no")]) == 0


def test_a_truncated_run_fails_before_anything_is_listed(tmp_path: Path) -> None:
    plain = _report(tmp_path / "p.json", {"t::a": "passed"})
    held = tmp_path / "held.txt"
    absent = str(tmp_path / "absent.json")
    assert check_run.main([str(plain), "--tls", absent, "--write-held", str(held)]) == 1
    assert not held.exists()


def test_gate_plain_fails_on_a_test_that_fails_in_the_clear(tmp_path: Path) -> None:
    """Without the flag a test failing in both runs is the plain gauge's
    finding; with it (RP-014, Joe 2026-12-02) it fails the comparison."""
    plain = _report(tmp_path / "p.json", {"t::a": "passed", "t::b": "failed"})
    tls = _report(tmp_path / "t.json", {"t::a": "passed", "t::b": "failed"})
    assert check_run.main([str(plain), "--tls", str(tls)]) == 0
    assert check_run.main([str(plain), "--tls", str(tls), "--gate-plain"]) == 1
    # Passing over TLS does not excuse failing in the clear.
    tls_ok = _report(tmp_path / "o.json", {"t::a": "passed", "t::b": "passed"})
    assert check_run.main([str(plain), "--tls", str(tls_ok), "--gate-plain"]) == 1


def test_gate_plain_leaves_out_what_a_shared_runner_cannot_pass(tmp_path: Path) -> None:
    shadow = "tests/test_concurrency_async.py::test_type_error_shadow"
    notify = "tests/test_notify.py::test_notify"
    plain = _report(tmp_path / "p.json", {shadow: "failed", notify: "failed", "t::a": "passed"})
    tls = _report(tmp_path / "t.json", {shadow: "failed", notify: "failed", "t::a": "passed"})
    gated = [str(plain), "--tls", str(tls), "--gate-plain"]
    assert check_run.main(gated) == 1
    assert check_run.main([*gated, "--shared-runner"]) == 0
    assert check_run.plain_ungated_reason(shadow) is not None
    assert check_run.plain_ungated_reason("t::a") is None
    # Anything else failing in the clear still fails a shared runner's lane.
    worse = _report(tmp_path / "w.json", {shadow: "failed", notify: "passed", "t::a": "failed"})
    assert check_run.main([str(worse), "--tls", str(tls), "--gate-plain", "--shared-runner"]) == 1


def test_a_plain_failure_that_passes_when_run_again_does_not_fail(tmp_path: Path) -> None:
    plain = _report(tmp_path / "p.json", {"t::a": "failed", "t::b": "failed", "t::c": "passed"})
    tls = _report(tmp_path / "t.json", {"t::a": "passed", "t::b": "passed", "t::c": "passed"})
    held = tmp_path / "plain-held.txt"
    base = [str(plain), "--tls", str(tls), "--gate-plain"]
    assert check_run.main([*base, "--write-plain-held", str(held)]) == 0
    assert held.read_text().splitlines() == ["t::a", "t::b"]
    both = _report(tmp_path / "r1.json", {"t::a": "passed", "t::b": "passed"})
    one = _report(tmp_path / "r2.json", {"t::a": "passed", "t::b": "failed"})
    assert check_run.main([*base, "--plain-rerun", str(both)]) == 0
    assert check_run.main([*base, "--plain-rerun", str(one)]) == 1
    assert check_run.main([*base, "--plain-rerun", str(tmp_path / "absent.json")]) == 1


def test_plain_rerun_options_need_gate_plain(tmp_path: Path) -> None:
    plain = _report(tmp_path / "p.json", {"t::a": "passed"})
    tls = _report(tmp_path / "t.json", {"t::a": "passed"})
    held = str(tmp_path / "h.txt")
    assert check_run.main([str(plain), "--tls", str(tls), "--write-plain-held", held]) == 2
    assert check_run.main([str(plain), "--gate-plain"]) == 2
