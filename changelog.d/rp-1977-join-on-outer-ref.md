### A subquery reading the outer row in both its JOIN ON and its WHERE is answered

The Rust PostgreSQL server ran a correlated subquery whose WHERE keys on the
outer row once for all outer rows, checking that its FROM read no outer
value, but that check never looked inside a JOIN's ON. `select count(*) from
e where exists (select 1 from e e9 join e e8 on e8.a = e.a where e9.a = e.a)`
raised 42P02 `there is no parameter $1`; it now answers as PostgreSQL does.

#### Fixed

- A JOIN ON that reads the outer row keeps its subquery on the per-row path.
  Fixes RP-1977 (tests/backlog/test_rp_nonnullable.py::test_a_subquery_reads_the_outer_row_in_its_on_and_its_where)
