### A view's, materialized view's or sequence's comment follows the relation

The Rust PostgreSQL server kept these comments by name, so a dropped view's
comment came back on a new view of its name, a rename lost it, and a
sequence's was never read back. It now keeps each by the relation's oid, as
`pg_description` does.

#### Fixed

- `COMMENT ON VIEW / MATERIALIZED VIEW / SEQUENCE` is keyed by the relation's
  oid: it follows `ALTER ... RENAME`, is not a new relation's after a drop,
  and a sequence's shows in `obj_description`.
  Fixes RP-1695 (tests/backlog/test_rp_found_rp1370.py::test_sequence_comment_is_read_back, tests/backlog/test_rp_found_rp1370.py::test_comment_follows_its_relation)
