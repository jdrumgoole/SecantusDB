### An aggregate behind a `$nin` explains and runs in SBE

The Rust MongoDB server now builds mongod 8.2.11's slot-based plan for an
aggregate whose filter is a `$nin` of two or more values, such as
`{"a": {"$nin": [1, 2]}}`: the planner's `$not: {$in}`, printed and run as
the negation of the `$in`'s `traverseF` / `isMember` program. Such an
aggregate kept the classic `$cursor` shape before. A dotted `$nin` holding
null still does.

#### Fixed

- `explain` of an aggregate behind a `$nin` prints, and the server runs,
  mongod's SBE plan (RM-071 in part,
  `tests/mongod_live/test_sbe_filtered_front_explain.py`).
