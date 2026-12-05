### Headless fix sessions stop their own watchers before reporting

A headless `/fix-one` session waits for every background task it started
before it exits. On 2026-12-03 one session (RM-997) left a loop waiting
for a log it had deleted in its teardown, and held its lane 36 minutes
after the work was done. The `fix-one` skill now says to wait on a gate
with `scripts/detached_run.py wait`, never a loop polling a log, and to
stop every background task before the report.

#### Fixed

- `scripts/fix_many.sh`: after clearing a lane's incremental build state
  over its cap, the next item's summary line reported the size from before
  the clear; it now reports 0.
