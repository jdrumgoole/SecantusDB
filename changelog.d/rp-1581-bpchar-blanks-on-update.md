### A parent key changed only in its trailing blanks takes its ON UPDATE action

The Rust PostgreSQL server compared a referenced `bpchar` key trimmed, so
`update p set a = 'k    '` over `'k  '` fired no ON UPDATE action.
PostgreSQL's `ri_KeysEqual` compares the parent's key bytewise.

#### Fixed

- ON UPDATE CASCADE now carries the new blanks to the child, ON UPDATE
  RESTRICT refuses the change with 23503, and SET NULL / SET DEFAULT act;
  NO ACTION still passes, as the new key still matches the child
  (`ri_Check_Pk_Match`), as on PostgreSQL 15.

Fixes RP-1581 (tests/backlog/test_rp_found_rp1341.py::test_a_parent_key_changed_only_in_its_blanks_cascades, tests/backlog/test_rp_found_rp1341.py::test_a_restricted_key_changed_only_in_its_blanks_is_refused)
