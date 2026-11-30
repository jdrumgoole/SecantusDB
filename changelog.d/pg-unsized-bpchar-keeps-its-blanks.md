### Rust PG server: an unsized `bpchar` column keeps its trailing blanks

PostgreSQL stores a `bpchar` with no length exactly as written:
`create table t as select 'xy '::bpchar a` holds three bytes, and so does a
plain `a bpchar` column given `'xy '`. The Rust PostgreSQL server stored
every `bpchar` with its trailing blanks trimmed, so `octet_length`, `||`,
a cast to `text`, `min`/`max` and the value a client reads back all lost
them. It now keeps the value as written. Comparisons still ignore the
blanks, as `bpchareq` does: `=`, `IN`, ranges, joins, GROUP BY and
DISTINCT treat `'xy'` and `'xy '` as equal, and every index over such a
column is keyed on the trimmed value. That includes the PRIMARY KEY, a
UNIQUE (deferrable, partial, `NULLS NOT DISTINCT`), an all-`=` EXCLUDE
and a plain CREATE INDEX. This is the last step of RP-693.

A plain CREATE INDEX made by an earlier build over an unsized `bpchar`
column is an index over the value. A filter on the column now runs
without it (the rows are right, the plan is a Seq Scan). Drop the index
and create it again to restore the index scan. No UNIQUE is affected: every store
this build opens (format 13) was written after UNIQUE over such a column
became the trimmed key.

#### Fixed

- An unsized `bpchar` column keeps the value as written through INSERT,
  INSERT ... SELECT, CREATE TABLE AS, COPY, UPDATE (constant or per-row),
  ON CONFLICT DO UPDATE, MERGE, a trigger's `NEW` and a column DEFAULT
  (an ADD COLUMN's included). A sized `char(n)` is still stored trimmed
  and padded on output, as before.
- A plain CREATE INDEX on such a column is keyed on the trimmed value, so
  `a = 'k'` is an Index Scan that finds `'k  '`, as on PostgreSQL.
- A foreign key compares a `bpchar` key without its trailing blanks, in
  both directions. A child `'x '` meets a parent `'x'`, and ON DELETE /
  ON UPDATE CASCADE finds such children; a cascade writes the parent's
  new value as written.
- ALTER TABLE ... ADD PRIMARY KEY over such a column takes the
  written-key layout (the value as written, the key trimmed), and every
  `bpchar` value it moves into a key is trimmed.
- `min` / `max` over `bpchar` compare by `bpcharcmp` and keep the value
  already held on a tie (`bpchar_smaller`).
- A deferrable UNIQUE over `bpchar` compares its keys without trailing
  blanks when it is checked.
- An all-`=` EXCLUDE over an unsized `bpchar` reports a violation as
  23P01, `conflicting key value violates exclusion constraint`, as
  PostgreSQL does; it was 23505.
- A duplicate unsized `bpchar` PRIMARY KEY's DETAIL names the column
  (`Key (a)=(k) already exists.`); it named `_id`.

Fixes RP-693 (tests/backlog/test_rp_found_rp672.py::test_create_table_as_of_an_unsized_bpchar_keeps_its_blanks)
Fixes RP-1342 (tests/backlog/test_rp_found_rp693.py::test_an_excluded_bpchar_reports_the_exclusion)
Fixes RP-1343 (tests/backlog/test_rp_found_rp693.py::test_a_written_bpchar_key_violation_names_its_column)

Filed: RP-1340 (a unique violation's DETAIL shows the key trimmed, not
the new value as written) and RP-1341 (a composite primary key's
`bpchar` member is still stored trimmed).
