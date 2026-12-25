### EXPLAIN EXECUTE explains a prepared statement's plan

After `prepare p(int) as select b from t where a = $1`, `explain (costs off)
execute p(5)` was refused with 0A000 `EXPLAIN of this statement is not
supported yet`. PostgreSQL 15.20 prints the plan of the prepared query for
those arguments: `Index Scan using t_pkey on t`, `Index Cond: (a = 5)`.

#### Fixed

- `EXPLAIN [ (options) ] EXECUTE name [ (args) ]` explains the prepared
  statement's plan for its arguments, under every option, ANALYZE included.
- EXECUTE with the wrong number of arguments carries PostgreSQL's DETAIL,
  `Expected 1 parameters but got 2.`

Fixes RP-1594
(`tests/backlog/test_rp_found_rp1313.py::test_explain_execute_prints_the_prepared_plan`,
`tests/backlog/test_rp_explain_execute.py`).
