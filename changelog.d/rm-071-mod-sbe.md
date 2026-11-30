### An aggregate behind a `$mod` explains and runs in SBE

The Rust MongoDB server now builds mongod 8.2.11's slot-based filter for a
`$mod`: the remainder of the value truncated and converted to an int64,
compared with the one asked for, on one field or a dotted path and under a
`$not` too.

#### Changed

- RM-071 in part (tests/mongod_live/test_sbe_filtered_front_explain.py).

#### Fixed

- `explain`'s `parsedQuery` truncates a large decimal `$mod` argument
  exactly, not through a double
  (tests/mongod_live/test_sbe_filtered_front_explain.py).
