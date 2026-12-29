### An empty tsquery sends its NOTICE once, and only when a query runs

The Rust PostgreSQL server sent `text-search query doesn't contain lexemes`
NOTICEs while only planning a statement, and twice per empty value while
running one. It now sends exactly what PostgreSQL 15 does.

#### Fixed

- EXPLAIN or PREPARE of a statement with `numnode(c::tsquery)` no longer
  sends four NOTICEs: a probe evaluation the planner runs to type an
  argument (`correlated::without_side_effects`) now drops the NOTICEs it
  raises.
- A tsquery value read again -- a function's argument, an operand of `@@`
  or of a comparison, the binary send -- no longer raises the empty-query
  NOTICE a second time; only the cast that made it does, once a row.

Fixes RP-1783 (tests/backlog/test_rp_found_rp423.py::test_planning_a_cast_to_tsquery_sends_no_notice), with the regression test tests/backlog/test_rp_found_rp423.py::test_an_empty_tsquery_value_sends_one_notice_per_cast.
