### A weekly CI run that does not pass opens an issue

Nobody was told when the weekly Tests run failed. Now a run that ends any way
but passing opens a GitHub issue, or comments on the one already open. It also
covers a run cancelled before any job started, as the one on 2026-11-30 was
when a push to `main` took its place in the queue. The weekly run now waits in
a queue of its own.

CI's `test` job also runs on Python 3.13, beside 3.12.

#### Added

- `.github/workflows/weekly-alert.yml`, `scripts/weekly_alert.sh`: the alert.
  Fixes RM-014
  (`tests/test_weekly_alert.py::test_a_failed_run_opens_an_issue`).

#### Fixed

- `.github/workflows/test.yml`: a push to `main` can no longer cancel a waiting
  weekly run (`tests/test_weekly_alert.py::test_a_push_cannot_cancel_the_weekly_run`),
  and the `test` job runs on Python 3.12 and 3.13.
