### An aggregate behind an `$or` holding an `$in` runs in SBE

The Rust MongoDB server now explains and runs an aggregate whose `$match`
is a top-level `$or` with an `$in` or `$nin` branch as mongod 8.2.11 does:
in the slot-based engine, the `$in`'s values read from the command's `$or`.

#### Fixed

- RM-071 in part: an `$or` holding an `$in` or `$nin` is no longer
  explained as the classic `$cursor` shape
  (tests/mongod_live/test_sbe_filtered_front_explain.py::test_filtered_front_explain_matches_mongod).
