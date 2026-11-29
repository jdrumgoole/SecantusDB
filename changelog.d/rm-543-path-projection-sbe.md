### A projection of a path explains as SBE under `queryFramework: "sbe"`

A `find` projecting a dotted path (`{"d.e": 1}`, `{"d.e": 0}`) under a
`queryFramework: "sbe"` query setting was explained in the classic shape.
It now prints and runs mongod 8.2.11's slot program: a
`PROJECTION_DEFAULT` with nested `MakeObj` specs.

#### Fixed

- A path projection's plan is mongod's: inclusions and exclusions, several
  paths under one field, deeper paths, `_id` paths, one kept field read by
  the scan (`newBsonObj` over a nested `makeBsonObj`), under a skip and a
  limit, and over a sort. Part of RM-543, which stays open for an
  index-served `find`, a sort on a path and a computed projection.

Fixes RM-543 in part (tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_find_in_and_projection_are_mongods)
