### Rust MongoDB server: a computed projection explains as SBE under `queryFramework: "sbe"`

mongod 8.2.11 runs a `find` with a computed projection in SBE when a query
setting asks for it, and explains it as that slot program. This server
explained it in the classic shape.

#### Fixed

- An unsorted `find` over a collection scan whose projected fields, `_id`
  aside, are all computed is explained as mongod's `newBsonObj` over a
  `project` of the computed values, with its skip and limit, when each is a
  top-level field, a constant or an `$add` of fields and numbers. Other
  computed projections are still explained in the classic shape.

Fixes RM-543 in part (tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_computed_projection_is_mongods).
