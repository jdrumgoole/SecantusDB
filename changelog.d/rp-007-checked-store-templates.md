### Rust PG server: a prepared write into a `varchar(n)` or `smallint` column reuses its plan

A prepared INSERT or UPDATE is learned as a template after two executions
and then reused with each execution's values, so long as every value it
stores lands in its column unchanged. Until now that held only for
`int4`, `int8`, `float8`, `text` and `uuid` columns, so a write into a
`varchar(n)` column, the type an ORM declares for most strings, was
planned again on every Execute. On Linux (release build, one transaction
block, 5,000 statements) a prepared INSERT into such a table went from
160 to 133 microseconds and an UPDATE of its `varchar` column from 325 to
264.

#### Changed

- A template may store into a `varchar(n)` column (a string of at most n
  characters), an unbounded `varchar` and a `smallint` column (an int32
  in its range). Each execution runs that one check on its own value
  first. A value that fails it is planned afresh, so it meets
  PostgreSQL's own answer: `value too long for type character varying(n)`
  (22001), a string longer only by blanks cut to n, or
  `smallint out of range` (22003). Part of RP-007
  (`tests/test_rust_pgserver_slice.py::test_a_template_stores_into_a_checked_column_only_what_passes_its_check`).
