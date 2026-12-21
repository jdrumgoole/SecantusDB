### `dint[] || int[]` is typed `integer[]`

`||` over arrays resolves `anycompatiblearray` as PostgreSQL does: the
elements' type when every one is the same (a domain kept), otherwise their
base types' common type.

#### Fixed

- `array[dd] || array[k]` with `dd` a domain over `int` was typed `dint[]`;
  it is `integer[]`, as on PostgreSQL 15.
  Fixes RP-1625 (tests/backlog/test_rp_found_rp1353.py::test_domain_array_concatenated_with_its_base_array)
