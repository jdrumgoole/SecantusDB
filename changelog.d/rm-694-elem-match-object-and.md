### `$planCacheStats` sizes an object `$elemMatch` over several predicates

The Rust MongoDB server read the canonical `{$elemMatch: {$and: [...]}}` of
an object `$elemMatch` over several predicates as the value form, and sized
its plan cache entry 160 bytes short of mongod 8.2.11's.

#### Fixed

- `estimatedSizeBytes` for `{a: {$lt: 5}, d: {$elemMatch: {e: {$lt: 2}, f:
  null}}}` read from `a_1` is mongod's 3486: an `ELEM_MATCH_OBJECT` over an
  `AND` of the two predicates. Read from the `$elemMatch`'s own index the
  field is still left out (RM-694).

Fixes RM-694 in part (tests/backlog/test_rm_found_2026_11_08_rm341.py::test_an_object_elem_match_of_two_predicates_reports_its_size)
