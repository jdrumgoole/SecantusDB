### Rust MongoDB server: a covered `find` with a key filter runs in SBE

Under `queryFramework: "sbe"`, a `find` whose projection an index covers and
whose `$mod` the index scan checks on its keys is now explained and run as
mongod 8.2 runs it: a `filter` over the `ixseek` on the key field's slot,
with no `traverseF`. A filter stage that reads everything under it now also
keeps the index seek's read past its last entry, as mongod counts it.

#### Fixed

- Fixes RM-543 in part (tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_covered_find_is_mongods)
