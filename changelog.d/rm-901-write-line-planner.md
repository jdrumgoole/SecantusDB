### Rust MongoDB server: a write's `Slow query` line says how its plan was chosen where mongod does

A contested update or delete now prints `fromMultiPlanner` / `fromPlanCache`
on its `WRITE` statement line, as mongod 8.2.11 does, and no longer on its
`COMMAND` line; a write planned as a rooted `$or` prints neither.

#### Fixed

Fixes RM-901 (tests/backlog/test_rm_355_364.py::test_a_write_line_says_how_its_plan_was_chosen)
