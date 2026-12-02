### A partial index's predicate raises its errors on the Rust PostgreSQL server

A partial index over plain columns whose predicate can fail, such as
`create index on d (a) where 10 / (a - 1) > 0`, now behaves as it does on
PostgreSQL. Building it over a row where the predicate fails raises the
error (22012 `division by zero`) and leaves no index. A `CONCURRENTLY`
build leaves the index invalid and not ready. Once the index exists,
every INSERT, UPDATE, `ON CONFLICT` insert and COPY of a row whose
predicate fails is refused with that error.

Before this fix the server built the index and let those writes in. A
UNIQUE index treated the error as "the predicate does not hold", and a
non-unique index never evaluated its predicate at all.

#### Fixed

- `secantus-pg`: a plain-column partial index's SQL predicate
  (`sqlPredicate`) is computed for every row when the index is built,
  including a rebuild after a failed `CONCURRENTLY`, and for every row
  written to its table afterwards, through the write paths expression
  indexes already use (`ExprIndex`, now `check_only` for such an index).
  Fixes RP-1455 (tests/backlog/test_rp_found_rp860.py::test_a_partial_index_predicate_that_errors_is_raised,
  tests/backlog/test_rp_found_rp860.py::test_a_unique_or_concurrent_partial_index_predicate_that_errors_is_raised).
- `secantus-pgplan`: a partial index's predicate prints a column that
  `quote_identifier` would quote with its quotes (`WHERE ("Mixed Col" >
  0)`), in `pg_indexes` and in the text kept to evaluate it. Fixes RP-1770
  (tests/backlog/test_rp_found_rp860.py::test_a_partial_index_predicate_quotes_its_columns).
