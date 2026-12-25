### A cancel late in a large statement's Parse no longer waits out a planning pass

A cancel is seen at the planner's next cancellation point, and over a very
large statement some passes ran for too long between two of them: with a
400,000-item `IN` list the longest was 3.8% of the whole Parse, which on a
slow machine is over half a second (0.71 s on a CI runner, where PostgreSQL
answers in about 0.015 s). The longest is now 1.2%.

#### Fixed

- `secantusd-pg`: typing an `IN` list's members (in the operator check and
  in a FROM-less select list), the scan of the statement's text for a
  number run into a name, the copies and comparisons of the whole statement
  an `EXPLAIN` makes, and the passes that open `plan_node` each have
  cancellation points inside or around them. The join-side pull-up, join
  removal and `security_barrier` join passes no longer copy a statement with
  no FROM clause, which has nothing for them. RP-303's regression test
  (`tests/backlog/test_rp_named_parse_cancel.py::test_a_cancel_late_in_a_named_parse_is_honoured_as_promptly`),
  which failed on `main`'s CI on 2026-12-25, now prints the server's cancel
  trace on a miss.
