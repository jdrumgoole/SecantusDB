### A FROM-less SELECT's LIMIT is a Limit node, and a LIMIT may hold a subquery

`EXPLAIN select 1 limit 1` printed the `Result` alone. PostgreSQL puts a
`Limit` over it wherever a LIMIT or an OFFSET is needed, priced from the
`Result`'s row; the PostgreSQL server's `EXPLAIN` now draws and prices it
the same way, with the InitPlans of the select list on the Limit and its
`Output` under VERBOSE, including inside a subquery drawn as an InitPlan.

A subquery in a LIMIT or an OFFSET, such as `select a from e order by a
limit (select 2)`, was refused with "argument of LIMIT must be type
bigint, not type text". It is now evaluated as the statement's other
subqueries are, and the statement answers as PostgreSQL does.

#### Fixed

- Fixes RP-2063 (`tests/backlog/test_rp_target_initplans.py::test_a_from_less_limit`,
  `tests/backlog/test_rp_fromless_limit.py`).
