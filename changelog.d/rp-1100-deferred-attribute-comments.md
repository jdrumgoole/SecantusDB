### Comments on a composite type's attributes no longer slow the first query after DDL

Every table has a row type in the same catalog as the composite types. When
the Rust PostgreSQL server learned to keep comments on a composite type's
attributes, it looked for them in every one of those row types after each
DDL statement, whether or not anything asked for a comment. On a schema of
3,200 tables the first catalog query after a `CREATE TABLE` took about
0.9 ms longer in a debug build. The comments are now listed when a statement
first asks for one, as a table's already were.

#### Fixed

- `secantus-pg`: `object_comments_builder` lists composite attribute
  comments in its deferred derivation, not for each catalog version (RP-1100
  in part,
  `tests/backlog/test_rp_catalog_latency.py::test_the_first_catalog_query_after_ddl_costs_the_same_at_3200_tables_within_a_tenth`).
