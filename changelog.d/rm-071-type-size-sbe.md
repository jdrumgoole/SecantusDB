### An aggregate behind a `$type` or a `$size` explains and runs in SBE

The Rust MongoDB server now builds mongod 8.2.11's slot-based filter for a
`$type` (`typeMatch` of its types' mask) and a `$size` (`getArraySize`). A
`$size`, and a `$type` whose types include the array, reads the last field
of its path whole rather than traversing it.

#### Changed

- RM-071 in part (tests/mongod_live/test_sbe_filtered_front_explain.py).

#### Fixed

- `explain`'s `parsedQuery` lists a `$type`'s codes once each, in order and
  with `"number"` first, under a `$not` too, and prints a `$size` as an
  int32 (tests/mongod_live/test_sbe_filtered_front_explain.py).
