### Stage-counter comparisons run with timed yields off

mongod yields, saving and restoring every stage, once an operation has run
`internalQueryExecYieldPeriodMS` (10 ms), which load decides. On a loaded CI
runner (run 46640820465, mongod 8.2.12) a contested count of 40 documents
yielded once on mongod and not on this server, so the comparison of every
stage's `saveState` / `restoreState` failed. The tests that compare those
counters now turn the period off on both servers for their duration, as the
RM-185 tests already did.

#### Fixed

- `tests/mongod_live/test_command_stage_works.py`, `tests/backlog/test_rm_found_rm917.py`
  and `tests/backlog/test_rm_found_rm914.py` run with time-based yields off on
  both servers (`tests/backlog/opdebug.py::no_timed_yields_on`).
