### A composite primary key keeps its bpchar values as written

PostgreSQL compares `bpchar` values without their trailing blanks but stores
them as they were written. The Rust PostgreSQL server already did this for a
single-column primary key. A member of a composite key still lost its blanks,
because the key itself was the only place its value was stored. Each member now
keeps its value in its own field, and the key holds the trimmed copy, so `'a'`
and `'a  '` are still one key while `octet_length` sees what was written. A
table created before this change keeps its layout and its answers. A build from
before it cannot read a table created after it correctly.

Checking composite keys against PostgreSQL 15.20 turned up older bugs, some of
them serious and not limited to `bpchar`. On any table with a composite primary
key, `SELECT ... FOR UPDATE` and `FOR SHARE` took no row lock, `WHERE CURRENT
OF` changed nothing, and an `UPDATE` left expression indexes stale, so a unique
one admitted duplicates. A key column filled by a `DEFAULT`, or by a `COPY` that
listed its columns in another order, could also admit a duplicate key. On any
table, renaming a column on either side of a foreign key turned that key off:
orphan rows were accepted and `ON DELETE CASCADE` did nothing. All of these are
fixed.

A store written by an earlier build may already hold duplicate keys, orphan rows
or stale expression index entries from these bugs. Upgrading does not repair
them, and a foreign key whose column was renamed before upgrading stays off
until it is dropped and added again. Check such tables for duplicates and
orphans, and rebuild their unique expression indexes.

#### Fixed

- `secantus-pgcatalog` / `secantus-pgplan` / `secantus-pg`: an unsized `bpchar`
  member of a composite PRIMARY KEY is stored as written under its own name,
  and `_id.<name>` is derived from it trimmed. The catalog records that field
  as the column's `key_field`. This is an on-disk layout change for those
  tables only. A 23505's DETAIL shows the values as written, in the key's
  declared order.
  Fixes RP-1341 (tests/backlog/test_rp_found_rp693.py::test_a_composite_key_member_keeps_its_blanks).
- `secantus-pg`: code that read `_id` from a row whose composite key had been
  flattened found none and passed the row over. Row locks, `WHERE CURRENT OF`,
  expression index refresh and row versions now use the stored key.
  Fixes RP-1575 (tests/backlog/test_rp_found_rp1341.py::test_an_update_of_a_composite_key_table_refreshes_its_indexes,
  tests/backlog/test_rp_found_rp1341.py::test_a_row_lock_holds_on_a_composite_key_table,
  tests/backlog/test_rp_found_rp1341.py::test_where_current_of_finds_a_composite_key_row).
- `secantus-pg`: a composite key is stored in table-column order whatever
  filled its columns, so a duplicate is always 23505. COPY derives a `bpchar`
  key before its checks, so a foreign key on that column is checked.
  Fixes RP-1576 (tests/backlog/test_rp_found_rp1341.py::test_a_composite_key_is_one_key_however_its_columns_were_filled,
  tests/backlog/test_rp_found_rp1341.py::test_copy_checks_a_foreign_key_that_is_a_bpchar_primary_key).
- `secantus-pgplan` / `secantus-pg`: renaming a `bpchar` key column keeps its
  values' blanks, and changing a key column to or from `bpchar` moves its key,
  where later rows had no key and could be duplicates. `ALTER TABLE ... DROP
  CONSTRAINT t_pkey, ADD PRIMARY KEY (...)` in one statement no longer fails
  with 23502 and loses the old key's values.
  Fixes RP-1577 (tests/backlog/test_rp_found_rp1341.py::test_renaming_a_bpchar_key_keeps_its_values,
  tests/backlog/test_rp_found_rp1341.py::test_retyping_a_bpchar_key_moves_its_key,
  tests/backlog/test_rp_found_rp1341.py::test_one_alter_drops_a_key_and_adds_another).
- `secantus-pgplan`: a correlated subquery's `=` over `bpchar` or `char(n)`
  ignores trailing blanks, as `bpchareq` does, and against `text` trims only
  the `bpchar` side. `UPDATE ... FROM` and `DELETE ... USING` missed the same
  rows.
  Fixes RP-1578 (tests/backlog/test_rp_found_rp1341.py::test_a_correlated_equality_ignores_bpchar_blanks,
  tests/backlog/test_rp_found_rp1341.py::test_a_correlated_bpchar_text_equality_is_texteq).
- `secantus-pg`: RENAME COLUMN reaches the table's FOREIGN KEY, UNIQUE and
  PRIMARY KEY column lists, and the other tables' FOREIGN KEYs that reference
  the column.
  Fixes RP-1584 (tests/backlog/test_rp_found_rp1341.py::test_constraints_follow_a_renamed_column).
