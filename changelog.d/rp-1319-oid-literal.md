### An untyped literal given to an `oid` parameter is read by `oidin`, and an error in RETURNING undoes its write

On the Rust PostgreSQL server, an error raised in a `RETURNING` list no longer
leaves the write behind. Outside a transaction block, `INSERT ... RETURNING
1 / n` over a zero reported `division by zero` to the client and kept its row;
`UPDATE` and `DELETE` did the same. The list was computed as its rows were
sent, after the statement had committed. It is now computed before the
statement's transaction commits, so the error undoes the whole write, as on
PostgreSQL.

A call of a function with an `oid` parameter is also analysed as PostgreSQL
15.20 analyses it. The function is looked up by its argument types first, so
`pg_get_userbyid('abc'::text)` is 42883. An untyped literal is then read by
`oidin`, so `pg_table_is_visible('pg_class')` is 22P02 at the literal even where
the call would never run. Both used to answer NULL, or `unknown (OID=-1)`.

#### Fixed

- `secantus-pg`: a write's `RETURNING` rows are evaluated inside its
  transaction.
  Fixes RP-1532 (`tests/backlog/test_rp_oid_literal.py::test_an_error_in_returning_undoes_the_write`).
- `secantus-pgplan`: an untyped literal given to an `oid` parameter is coerced
  as the call is analysed, beside arguments of any type, and an untyped `$n`
  there is an `oid`; a call with an `oid` overload that takes none of its
  arguments is 42883, for the catalog functions too. `pg_get_userbyid` takes a
  regclass.
  Fixes RP-1319 (`tests/backlog/test_rp_catalog_reads.py::test_an_unknown_literal_for_an_oid_parameter_is_read_by_oidin`,
  `tests/backlog/test_rp_oid_literal.py::test_a_literal_is_read_once_its_function_is_found`).
- `secantus-pgplan`: a call's untyped literals are coerced in a `VALUES` list,
  `LIMIT` / `OFFSET`, an aggregate's `FILTER` and `ORDER BY`, a window,
  `RETURNING` and `ON CONFLICT`; `values (abs('-1'))` was 0A000.
  Fixes RP-1531 (`tests/backlog/test_rp_oid_literal.py::test_a_call_in_any_clause_has_its_literals_coerced`).
- `secantus-pgplan`: a string cast to `oid` is read by a port of `oidin`:
  `'-1'::oid` is 4294967295, and its errors carry PostgreSQL's text and
  position.
  Fixes RP-1533 (`tests/backlog/test_rp_oid_literal.py::test_a_string_cast_to_oid_is_read_by_oidin`).
- Files RP-1534 (literals for a catalog function's parameters of other types),
  RP-1535 (an argument whose type analysis does not know) and RP-1536 (a missing
  object named to a catalog function).
