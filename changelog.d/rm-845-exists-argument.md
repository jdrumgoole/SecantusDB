### Rust MongoDB server: `$exists` reads any argument as mongod does

`$exists` takes a value of any type. `explain` now shows the boolean it is
read as, and the planner sees it too, so an aggregate over
`{$exists: 1}` runs in SBE as one over `{$exists: true}` does.

#### Fixed

- `explain` prints `$exists: <truthy>` as `$exists: true` and
  `$exists: <falsy>` as its `$not`, including under `$not` and `$elemMatch`.
  A string, array or document is true, and so is a fraction such as 0.5.
  Fixes RM-845 (tests/backlog/test_rm_found_2026_11_28_rm071.py::test_explain_canonicalises_a_non_boolean_exists).
- `{$exists: Decimal128("1E-400")}` returned the documents without the field:
  it was read through a double, as 0.
  Fixes RM-1025 (tests/backlog/test_rm_found_2026_12_01_rm845.py::test_exists_reads_a_tiny_decimal_as_true).
- `explain` prints an `$all` of a value `$elemMatch` with its operators
  beside each other, not as an `$and` of them.
  Fixes RM-1026 (tests/backlog/test_rm_found_2026_12_01_rm845.py::test_all_of_a_value_elem_match_prints_its_operators).
