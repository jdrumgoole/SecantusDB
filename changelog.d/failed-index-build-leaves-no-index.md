### A failed CREATE INDEX on an expression leaves no index

`create index on d ((10 / (a - 1)))` over a row where `a` is 1 raised
`division by zero` and left the index behind. Every later INSERT or UPDATE
that made such a row then failed the same way, and the index's name stayed
taken. Nothing is left of a failed build now, as on PostgreSQL. DDL also
waits for writers on a table outside `public`, which it did not.

#### Fixed

- `create_expression_index` computes every row's key before it makes the
  index. If a key errors only as the rows take theirs, the index and the
  keys already written are removed. Fixes RP-1232
  (tests/backlog/test_rp_found_rp860.py::test_a_failed_index_build_leaves_no_index)
- A UNIQUE build reported a duplicate (23505) where a later row's key
  errors (22012). Fixes RP-1453
  (tests/backlog/test_rp_found_rp860.py::test_a_unique_build_computes_every_key_before_comparing)
- `CREATE INDEX`, `ALTER TABLE`, a rename, `DROP TABLE` and `CLUSTER` locked
  a table outside `public` under its bare name, so they did not wait for a
  transaction writing it. Fixes RP-1456
  (tests/backlog/test_rp_found_rp860.py::test_ddl_waits_for_a_writer_in_any_schema)
- A failed UNIQUE build's detail doubled an expression key's parentheses:
  `Key (((a + 0)))=(1)`. Fixes RP-1457
  (tests/backlog/test_rp_found_rp860.py::test_a_failed_unique_build_shows_its_key_once_parenthesised)
- A NULL in an expression index's key hid an error in a later expression,
  at the build and at every write. Fixes RP-1458
  (tests/backlog/test_rp_found_rp860.py::test_a_null_index_key_does_not_hide_a_later_keys_error)
- Filed RP-1454: a failed `CREATE INDEX CONCURRENTLY` leaves no invalid
  index.
- Filed RP-1455: an error in the predicate of a partial index over plain
  columns is ignored.
- Filed RP-1459: a write that reaches a table indirectly (a view, a
  function, a trigger, a foreign key) takes no lock on it.
- Filed RP-1460: MERGE does not find a target table outside `public`.
