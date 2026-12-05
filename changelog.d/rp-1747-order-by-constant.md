### Rust PostgreSQL server: an ORDER BY of a constant sorts nothing

An ORDER BY key that is a constant of the select list -- a literal, a
cast or folded expression, a stable call such as `now()`, a select-list
InitPlan's output, or a constant written in the ORDER BY itself -- is no
longer sorted on. PostgreSQL drops such a key's pathkey
(`pathkey_is_redundant`, `ec_has_const`), so `explain select a, 1 from e
order by 2` prints the scan alone, and `order by 2, a` sorts by `a` only.
The planner drops the key, so EXPLAIN and the executor agree; the rows
are as before. WITH TIES, a DISTINCT and a volatile key keep it.

#### Fixed

- EXPLAIN of an ORDER BY of a constant draws no Sort, and a Sort beside
  other keys lists only those.
  Fixes RP-1747 (tests/backlog/test_rp_target_initplans.py::test_an_order_by_of_a_constant_sorts_nothing)

#### Filed

- RP-2071: a constant key under WITH TIES still draws a Sort.
- RP-2072: a DISTINCT ordered by a constant is a Unique over a Sort, not
  a HashAggregate.
- RP-2073: a select-list InitPlan's own min/max InitPlan is numbered
  twice.
