### Rust MongoDB server: a projection computed from an index key runs in SBE

A `find` under `queryFramework: "sbe"` whose projection computes fields
from the keys of the index that serves it (`{_id: 0, z: "$x"}` over an
index on `x`) now prints and runs mongod 8.2.11's slot program, a
`newBsonObj` of the key's slots over the `ixseek` with no fetch, instead
of the classic plan.

#### Fixed

- Fixes RM-543 in part (tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_computed_projection_of_a_key_is_mongods)
