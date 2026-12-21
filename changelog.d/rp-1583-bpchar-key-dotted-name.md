### A key column under a dotted, `$` or `__` name keeps its blanks and is found by a filter

The Rust PostgreSQL server now keeps an unsized `bpchar` PRIMARY KEY column's
value as written whatever the column is called. It also finds a composite key's
row by a filter on a member named like `"x.y"`, and quotes such a name in a
duplicate key's DETAIL, as PostgreSQL 15 does.

#### Fixed

- A `bpchar` key column named `"x.y"`, `"$d"`, `"__k"` or `"_id"` lost its
  trailing blanks, since such a name cannot be a field a filter addresses.
  It now keeps its value in a field of its own, and keeps it across a
  RENAME COLUMN to or from such a name.
- A composite key's member under a dotted name was keyed at the nested
  path `_id.x.y`, so `where "x.y" = 1` found no row; the 23505 DETAIL now
  prints `Key ("x.y", b)`.

Fixes RP-1583 (tests/backlog/test_rp_found_rp1341.py::test_a_bpchar_key_under_a_dotted_name_keeps_its_blanks, ::test_a_bpchar_key_named_like_a_key_field_is_keyed_trimmed, ::test_a_composite_key_member_under_a_dotted_name_is_found)
