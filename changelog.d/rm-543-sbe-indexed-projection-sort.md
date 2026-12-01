### An index-served `find` with a projection or a sort explains as SBE under `queryFramework: "sbe"`

Under a query setting of `queryFramework: "sbe"`, a `find` that fetches
documents through an index and then projects or sorts them is now
explained, and run under `executionStats`, as the slot-based plan mongod
8.2.11 builds for it, not in the classic shape.

#### Fixed

- The projections and blocking sorts already built over a collection scan
  are built over the `nlj` of an index-served `find`, whose `seek` reads
  the fields they need. A sort the index gives builds no `sort` stage. A
  projection the index covers is still explained in the classic shape.
- The filter over an index-served fetch keeps its clauses in mongod's
  order in the slot-based plan, also under a pushed-down `$group` or
  `$lookup`.
- When a limit is met at the last entry of an index scan under a filter,
  `executionStats` no longer says the `ixseek` read past it (`isEOF`,
  `numReads`).

Fixes RM-543 in part (tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_indexed_find_is_mongods)
