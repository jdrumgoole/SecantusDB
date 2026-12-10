### A unique index no longer hides the sort-free plan of a single predicate

The planner's unique-index shortcut now follows `QueryPlannerIXSelect::stripUnneededAssignments` in mongod 8.2.11: only under an AND is the first equality a single-field unique index serves the whole plan. A query that is one predicate keeps every index it could read, so `find({a: 1}).sort({b: 1}).limit(1)` over `{a: 1, b: 1}` and a unique `{a: 1}` explains as LIMIT / FETCH / IXSCAN a_1_b_1, as on mongod.

#### Fixed

- Fixes RM-1120 (`tests/backlog/test_rm_express_user_index.py::test_a_unique_index_clears_the_other_plans_only_under_an_and`).
