### Rows with a `$`-named composite key can be updated and locked again

PostgreSQL allows a column named `"$binary"` or `"$date"`. When such a column
came first in a composite primary key, the Rust PostgreSQL server could no
longer update the table's rows: the statement failed with `cannot nest $ under
$in`. Row locks failed the same way, and `WHERE CURRENT OF` did not find its
row. The composite key work in RP-1341 introduced this. Before it, these
statements skipped such rows without an error. Every lookup of a row by its
stored key now matches the key as a value, whatever its columns are called.

Comparing these tables with PostgreSQL 15.20 turned up an older bug that affects
any table with a composite primary key. `SELECT ... FOR UPDATE` or `FOR SHARE`
through a view, a subquery in `FROM` or a join returned its rows but could leave
them unlocked, so another session could change them. The lock now follows each
row's stored id, as PostgreSQL's follows its ctid, and takes exactly the rows
returned. Locking a view or subquery whose own body is a join still locks
nothing, and is recorded as RP-1619.

#### Fixed

- `secantus-pg`: `ids_filter` builds every filter over a set of row ids, giving
  an id whose first key starts with `$` a `$eq` arm of its own. It is used by
  UPDATE's row versions, expression index refresh and RETURNING, by a write's
  residual WHERE, by FOR UPDATE / FOR NO KEY UPDATE, and where the heap model
  settles its tuples. `WHERE CURRENT OF` compares a composite key with `$eq`.
  Fixes RP-1612 (tests/test_rust_pg_dollar_names.py::test_a_composite_key_named_like_extended_json,
  tests/backlog/test_rp_found_rp1612.py::test_a_dollar_named_key_is_found_by_every_write,
  tests/backlog/test_rp_found_rp1612.py::test_a_row_lock_finds_a_dollar_named_key,
  tests/backlog/test_rp_found_rp1612.py::test_where_current_of_finds_a_dollar_named_key).
- `secantus-pgplan`: a row lock through a view, a FROM-subquery or a join finds
  its base rows by stored row id whatever key the table has, where it did so
  only for a table with a single-column key or none.
  Fixes RP-1618 (tests/backlog/test_rp_found_rp1612.py::test_a_lock_through_a_view_or_join_holds_on_a_composite_key,
  tests/backlog/test_rp_found_rp1612.py::test_a_lock_through_a_view_takes_only_the_row_returned).
