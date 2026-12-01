### Rust MongoDB server: a computed field beside a kept one explains as SBE under `queryFramework: "sbe"`

mongod 8.2.11 runs a `find` whose projection keeps some fields and computes
others in SBE when a query setting asks for it, and explains it as that slot
program. This server explained it in the classic shape.

#### Fixed

- An unsorted `find` over a collection scan whose projection computes fields
  beside fields or paths it keeps is explained as mongod's `makeBsonObj` with
  an `Add` per computed field, or as its `newBsonObj` when one field is kept.
  The computed values are those already built: a top-level field, a constant,
  or an `$add` of fields and numbers.

Fixes RM-543 in part (tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_computed_beside_kept_is_mongods).
