### An index scan over empty bounds examines no key

The Rust MongoDB server's explain counted one key for an index scan whose
bounds hold no interval for some field (`{a: {$gte: 99, $lt: 5}}`), where
mongod 8.2.11 is at EOF before it reads a key and reports
`totalKeysExamined: 0`, for a count and a find alike.

#### Fixed

- Fixes RM-995 (tests/backlog/test_rm_found_2026_12_01_rm909.py::test_a_count_over_empty_bounds_examines_no_key)
