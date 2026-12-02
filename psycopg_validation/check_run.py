"""Say whether a psycopg gauge run COMPLETED, and compare a TLS run with a
plain one.

A run that stopped part-way is a failure and never a pass: pytest-json-report
writes its file at sessionfinish, so a killed run leaves no report, or one
whose collected count exceeds the outcomes it holds. That check is the first
thing this does for every report it is given.

Usage::

    python -m psycopg_validation.check_run .validation/psycopg-raw-rust.json
    python -m psycopg_validation.check_run PLAIN.json --tls TLS.json
    python -m psycopg_validation.check_run PLAIN.json --tls TLS.json --shared-runner
    python -m psycopg_validation.check_run PLAIN.json --tls TLS.json --write-held IDS.txt
    python -m psycopg_validation.check_run PLAIN.json --tls TLS.json --rerun RERUN.json

With ``--tls`` the second report is held to the first: a test that fails over
TLS and passes in the clear is the server's TLS path answering differently,
and that is what the exit code reports. A test that fails in BOTH is printed
and does not fail the comparison; it is the plain gauge's finding.

``--write-held FILE`` writes the tests that failed over TLS only, one id to a
line, and exits 0; ``--rerun RERUN.json`` then takes a report of those tests
run again over TLS, and a test that passed the second time is printed and not
counted. A hosted runner fails a different timing test in each run (a
notification 60 ms late, a SIGALRM that lands while the client interpreter is
shutting down), and a single run cannot tell that from TLS answering
differently. A test that fails both times, or was not run again, still fails
the comparison.

``--shared-runner`` is for a hosted CI runner. There the tests in
`SHARED_RUNNER_NOISE` fail in one run and pass in the next whatever the
transport, so one failing over TLS and passing in the clear says nothing
about TLS. They are still printed, and they do not fail the comparison.
Without the flag every test counts, which is how a developer's machine runs
it.

``--gate-plain`` holds the PLAIN run to passing too (Joe, 2026-12-02, RP-014):
a test that fails in the clear fails the comparison, whatever TLS did. With
``--write-plain-held FILE`` those tests are written out to be run again in
the clear, and ``--plain-rerun RERUN.json`` reads that second run: one that
passed the second time is printed and not counted, as for TLS. On a shared
runner the `SHARED_RUNNER_NOISE` tests and `SHARED_RUNNER_SLOW` are printed
and not held.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

_BAD = ("failed", "error")

#: Tests whose verdict is a measurement taken in the CLIENT process, and
#: which a hosted runner fails now and then on its own: (what the test id
#: holds, why). Measured on `ubuntu-latest`, 2026-10-12, two runs of the suite
#: in the clear against one tree: 6 failures, then 31, where a Mac has none.
#: On a quiet Linux machine (Ubuntu 24.04 on WSL2, 16 cores, load under 1.5;
#: a release build of `8db35e7a8`, 2026-12-02) every one of them passed in
#: both transports, each NOTIFY within its window (0.50 to 0.51 s where 0.25
#: plus 0.25 is due): so the lateness is the shared runner and its debug
#: build, not Linux and not the server's delivery path (RP-014).
#:
#: What leaving them out of `--shared-runner` loses: a change that delays or
#: drops NOTIFY delivery over TLS only would not fail that lane. The same
#: tests are held to the comparison wherever the flag is not given.
SHARED_RUNNER_NOISE: tuple[tuple[str, str], ...] = (
    (
        "::test_notify",
        "asserts a NOTIFY sent 0.25 s in arrives within 25 to 50 ms of then; the runner's"
        " are 55 to 80 ms late in either transport",
    ),
    ("::test_notifies", "the same measurement, from a second thread"),
    (
        "::test_leak",
        "counts Python objects in the client before and after; 22 of its 72 cases"
        " failed in one run in the clear and none in the run before",
    ),
)


#: Tests a hosted runner cannot pass whatever the server does: (what the test
#: id holds, why). Left out of `--gate-plain` on a shared runner only.
#:
#: What leaving it out loses: the plain lane does not see this test's
#: throughput fall further. On a quiet Linux machine it passes (13.2 s of its
#: 20, release build, 2026-12-02), and a developer's run still holds it.
SHARED_RUNNER_SLOW: tuple[tuple[str, str], ...] = (
    (
        "test_concurrency_async.py::test_type_error_shadow",
        "150,000 prepared INSERTs from three connections against a 20 s timeout;"
        " PostgreSQL 16 itself takes 23 to 25 s on ubuntu-latest (RP-014)",
    ),
)


class Truncated(Exception):
    """The run did not account for every test it started."""


def load(path: Path) -> dict[str, str]:
    """A report's outcome per test id, or `Truncated` if the run stopped short."""
    if not path.exists():
        raise Truncated(f"{path}: no report -- the run did not reach sessionfinish")
    report = json.loads(path.read_text())
    summary = report.get("summary", {})
    tests = report.get("tests", [])
    started = summary.get("collected", 0) - summary.get("deselected", 0)
    if started <= 0:
        raise Truncated(f"{path}: the run started no tests")
    if len(tests) != started:
        raise Truncated(f"{path}: started {started} tests, {len(tests)} reported a result")
    return {t["nodeid"]: t["outcome"] for t in tests}


def describe(name: str, outcomes: dict[str, str]) -> None:
    counts: dict[str, int] = {}
    for outcome in outcomes.values():
        counts[outcome] = counts.get(outcome, 0) + 1
    print(f"{name}: {len(outcomes)} tests reported -- {dict(sorted(counts.items()))}")


def tls_only_failures(plain: dict[str, str], tls: dict[str, str]) -> list[str]:
    """Tests that fail over TLS and do not fail in the clear."""
    return sorted(t for t, o in tls.items() if o in _BAD and plain.get(t) not in _BAD)


def noise_reason(test: str) -> str | None:
    """Why `test` is not held to the comparison on a shared runner, if it is not."""
    return next((why for part, why in SHARED_RUNNER_NOISE if part in test), None)


def plain_ungated_reason(test: str) -> str | None:
    """Why a plain failure of `test` is not held on a shared runner, if not."""
    return noise_reason(test) or next(
        (why for part, why in SHARED_RUNNER_SLOW if part in test), None
    )


def _option(argv: list[str], name: str) -> tuple[str | None, list[str]]:
    """`(value, the rest)` for `name VALUE` in `argv`."""
    if name not in argv:
        return None, argv
    at = argv.index(name)
    if at + 1 >= len(argv):
        raise SystemExit(f"{name} needs a value")
    return argv[at + 1], argv[:at] + argv[at + 2 :]


def main(argv: list[str]) -> int:
    shared_runner = "--shared-runner" in argv
    gate_plain = "--gate-plain" in argv
    argv = [a for a in argv if a not in ("--shared-runner", "--gate-plain")]
    tls_path, argv = _option(argv, "--tls")
    write_held, argv = _option(argv, "--write-held")
    rerun_path, argv = _option(argv, "--rerun")
    write_plain_held, argv = _option(argv, "--write-plain-held")
    plain_rerun_path, argv = _option(argv, "--plain-rerun")
    plain_opts = write_plain_held or plain_rerun_path
    if (
        len(argv) != 1
        or ((write_held or rerun_path or gate_plain) and not tls_path)
        or (plain_opts and not gate_plain)
    ):
        print(__doc__, file=sys.stderr)
        return 2
    try:
        plain = load(Path(argv[0]))
        describe("plain" if tls_path else "run", plain)
        if not tls_path:
            for test in sorted(t for t, o in plain.items() if o in _BAD):
                print(f"FAILED {test}")
            return 0
        tls = load(Path(tls_path))
    except Truncated as exc:
        print(f"TRUNCATED RUN: {exc}", file=sys.stderr)
        return 1
    describe("tls", tls)
    if set(tls) != set(plain):
        missing = sorted(set(plain) ^ set(tls))
        print(f"the two runs did not run the same tests; {len(missing)} differ:", file=sys.stderr)
        for test in missing[:40]:
            print(f"  {test}", file=sys.stderr)
        return 1
    for test in sorted(t for t, o in plain.items() if o in _BAD):
        print(f"FAILED in the clear{' and over TLS' if tls[test] in _BAD else ''}: {test}")
    plain_failed = sorted(t for t, o in plain.items() if o in _BAD)
    plain_held = (
        [t for t in plain_failed if not (shared_runner and plain_ungated_reason(t))]
        if gate_plain
        else []
    )
    if gate_plain:
        for test in plain_failed:
            if test not in plain_held:
                print(f"FAILED in the clear, and not held to it on a shared runner: {test}")
    if write_plain_held is not None:
        Path(write_plain_held).write_text("".join(f"{t}\n" for t in plain_held))
        for test in plain_held:
            print(f"failed in the clear, to be run again: {test}")
    if plain_rerun_path is not None and plain_held:
        try:
            again = load(Path(plain_rerun_path))
        except Truncated as exc:
            print(f"TRUNCATED PLAIN RERUN: {exc}", file=sys.stderr)
            return 1
        passed_again = [t for t in plain_held if again.get(t) == "passed"]
        for test in passed_again:
            print(f"FAILED in the clear once, and passed when run again: {test}")
        plain_held = [t for t in plain_held if t not in passed_again]
    only = tls_only_failures(plain, tls)
    held = [t for t in only if not (shared_runner and noise_reason(t))]
    for test in only:
        if test not in held:
            print(f"FAILED over TLS only, and not held to it on a shared runner: {test}")
    if write_held is not None:
        # The tests to run again over TLS, for `--rerun`. Empty when there
        # are none, so the caller can tell without parsing anything.
        Path(write_held).write_text("".join(f"{t}\n" for t in held))
        for test in held:
            print(f"failed over TLS only, to be run again: {test}")
        return 0
    if write_plain_held is not None:
        return 0
    if rerun_path is not None and held:
        # A test that failed over TLS once and passes when run again failed
        # for a reason of that moment. One that fails again, or was not run
        # again, is the finding.
        try:
            again = load(Path(rerun_path))
        except Truncated as exc:
            print(f"TRUNCATED RERUN: {exc}", file=sys.stderr)
            return 1
        passed_again = [t for t in held if again.get(t) == "passed"]
        for test in passed_again:
            print(f"FAILED over TLS once, and passed when run again: {test}")
        held = [t for t in held if t not in passed_again]
    for test in held:
        print(f"FAILED over TLS only: {test}", file=sys.stderr)
    for test in plain_held:
        print(f"FAILED in the clear: {test}", file=sys.stderr)
    if held or plain_held:
        return 1
    if only:
        print(f"{len(only)} failed over TLS only; none of them is held against TLS (see above)")
    else:
        print("no test fails over TLS that passes in the clear")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
