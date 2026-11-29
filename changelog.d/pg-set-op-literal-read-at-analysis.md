### A set operation's untyped literal is read when the query is analysed

The Rust PostgreSQL server now reads a set operation's untyped string
literal with the column's common type while it analyses the query, as
PostgreSQL's `transformSetOperationTree` does through
`coerce_to_common_type`, so a statement that only analyses its query
refuses a literal that type cannot read, and each column's literal is read
before the next column's types are unified.

#### Fixed

- `explain`, `prepare ... as` and `create view ... as select 'a' union
  select 1` succeeded; they are 22P02 `invalid input syntax for type
  integer: "a"` at the `'a'`, as on PostgreSQL 15.20.
- `select 'a', 1 union select 1, 'x'::text` was 42804 `UNION types integer
  and text cannot be matched` at the second column; it is the first
  column's 22P02 at the `'a'`, as on PostgreSQL 15.20.

Fixes RP-1216 (tests/backlog/test_rp_found_rp1089.py::test_set_op_untyped_literal_read_at_analysis)
Fixes RP-1357 (tests/backlog/test_rp_found_rp1089.py::test_set_op_literal_read_before_later_mismatch)
