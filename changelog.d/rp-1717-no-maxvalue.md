### ALTER SEQUENCE ... NO MAXVALUE / NO MINVALUE restores the default bound

The Rust PostgreSQL server now treats `NO MAXVALUE` and `NO MINVALUE` on
`ALTER SEQUENCE` as PostgreSQL's `init_params` does.

#### Fixed

- `ALTER SEQUENCE s NO MAXVALUE` (or `NO MINVALUE`) puts the bound back to
  the default for the sequence's type and direction and forgets the values
  already logged; it used to leave the old bound in place.

Fixes RP-1717 (tests/backlog/test_rp_found_rp1418.py::test_alter_sequence_no_maxvalue_removes_the_bound)
