### An aggregate behind a `$nor` or a `$not` explains and runs in SBE

The Rust MongoDB server now builds mongod 8.2.11's slot-based filter for a
`$match` holding a `$nor`, at any depth, and for a `$not` of any comparison:
`!(...)` of the `||`s of a `$nor`'s children, or of a comparison's traversal.

#### Changed

- RM-071 in part (tests/mongod_live/test_sbe_filtered_front_explain.py).

#### Fixed

- A slot-based filter with two lists on one path, a `$nin` and an `$in`
  under a `$nor`, takes each list by its values. Both tests took the
  `$nin`'s list before, as the list was looked up by operator
  (tests/mongod_live/test_sbe_filtered_front_explain.py).
