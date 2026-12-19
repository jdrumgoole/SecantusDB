### A cancel late in a named Parse is honoured as promptly as an early one

`secantusd-pg` answers a cancel during a Parse with that Parse's 57014, as
PostgreSQL does, but a cancel landing late in a named Parse of a large
FROM-less `EXPLAIN` could wait more than a second for it. The record such a
Parse keeps for `pg_prepared_statements` describes the statement, and that
describe deparsed the select list for a VERBOSE `Output` line nobody had asked
for, past the planner's last cancellation point. It ran 1.3 s on a 400,000-item
`IN` list in a debug build, and a cancel landing there was answered only when it
finished. RP-303's regression test met this on a CI runner on `main` (a cancel
honoured 0.61 s after it was sent).

The Output is now deparsed only under VERBOSE, as `ExplainNode` calls
`show_plan_tlist` only then. Among the cancels this change measures, the
latest is now honoured 0.235 s after it is sent, where it took 1.156 s before.

#### Fixed

- `secantus-pgplan`: `plan_explain_statement` deparses a FROM-less select's
  target list only under VERBOSE: its own, or that of the EXPLAIN whose
  InitPlan it plans, so an InitPlan's `Result` keeps its `Output` line.
  Cancellation points now sit between its
  rewrite passes and between its option passes, after the EXPLAIN is
  planned, and around the target loop of `plan_select_constant`.
- `secantus-pg`: the describe in a named statement's `pg_prepared_statements`
  record runs with the expression walks as cancellation points, as the
  describe of `analyse_at_parse` does. The Parse's own check after the record
  takes what a walk saw.

Measured on Windows, debug build, a named Parse of
`explain select pg_sleep(3), n in (<400,000 items>)`, with a cancel sent at
5%, 15%, ... 95% of the Parse (ten cancels):

| | slowest cancel | named Parse |
| --- | --- | --- |
| before | 1.156 s | 6.8 s |
| after | 0.235 s | 5.7 s |

Regression test: `tests/backlog/test_rp_named_parse_cancel.py::test_a_cancel_late_in_a_named_parse_is_honoured_as_promptly`
(RP-303). Before the fix it failed with cancels honoured 1.34 s and 1.36 s
after they were sent.
