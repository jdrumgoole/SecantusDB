### Rust PG server: `ADD CONSTRAINT ... UNIQUE USING INDEX` takes the index it names

`ALTER TABLE t ADD CONSTRAINT k UNIQUE USING INDEX i` used to ignore `i`
and build a constraint over no columns. It now makes `i` the constraint's
index, renamed to `k` with PostgreSQL's NOTICE, and refuses an index that
is not valid or not unique at the constraint, as PostgreSQL 15 does.

#### Fixed

- `UNIQUE USING INDEX` resolves the index's columns, renames it to the
  constraint (`ALTER TABLE / ADD CONSTRAINT USING INDEX will rename index
  ...`), and refuses an invalid (55000) or non-unique (42809, with its
  DETAIL) index. `ADD PRIMARY KEY USING INDEX`'s refusals now point at the
  constraint and carry the same DETAIL, and its rename NOTICE is raised
  when the constraint is named differently from the index.

Fixes RP-1766 (tests/backlog/test_rp_found_rp1454.py::test_add_unique_using_index_takes_the_index_over)
