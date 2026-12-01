### The backlog verifier fails a run that did not account for every test

`tools/backlog.py verify` looked for failed regression tests among the
results that were reported. A test whose process died, say killed by a
timeout with its xdist worker, reports none, so the run passed. The tests
collected are now compared with those that reported.

#### Fixed

- `verify` prints `INCOMPLETE` and fails when a collected test never
  reported, an xdist worker died, or pytest did not finish collecting
  (`tests/test_backlog_incomplete.py`).
