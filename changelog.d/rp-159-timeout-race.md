### RP-159's typed-setting scenario no longer arms a 2 ms statement timeout

`tests/backlog/test_rp_batch33.py`'s scenario "a setting's value is read and
shown as its type does" set `statement_timeout = '1500us'` (2 ms) and then
ran `SHOW` and `RESET` under it. On a loaded CI runner one of them ran past
2 ms and was cancelled (57014; PR #3573, run 47506758247, first attempt),
which PostgreSQL would do as well: the server starts the timer when a
statement starts, as PostgreSQL does. The case now rounds `1500us` on
`lock_timeout`, a millisecond setting with the same answers on PostgreSQL
15 (`SET`, `2ms`, `RESET`) that no statement in the scenario waits on.

#### Fixed

- A timing race in RP-159's regression test
  (`tests/backlog/test_rp_batch33.py::test_scenario`).
