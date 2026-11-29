### `$planCacheStats` sizes an object `$elemMatch` of several predicates read from its index

An entry whose winning plan reads `{d: {$elemMatch: {e: ..., f: ...}}}`
from `d.e_1` now lists `estimatedSizeBytes`, as mongod 8.2.11 does.

#### Fixed

- The predicate on the index's leading field carries the index tag, and the
  `AND` and `ELEM_MATCH_OBJECT` above it take it too (4331 on macOS arm64).
  Fixes RM-694 in part (tests/backlog/test_rm_found_2026_11_08_rm341.py::test_an_object_elem_match_of_two_predicates_read_from_its_index_reports_its_size)
