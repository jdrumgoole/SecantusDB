### An aggregate behind a dotted `$in` holding null explains and runs in SBE

The Rust MongoDB server now builds mongod 8.2.11's slot-based plan for an
aggregate whose filter is an `$in` holding null on a dotted path, such as
`{"d.e": {"$in": [null, 1]}}`: each level is traversed only when it is an
object or an array, and a missing level matches unless its parent is an
array, with `isMember` at the leaf. Such an aggregate kept the classic
`$cursor` shape before.

#### Fixed

- `explain` of an aggregate behind a dotted `$in` holding null prints, and
  the server runs, mongod's SBE plan (RM-071 in part,
  `tests/mongod_live/test_sbe_filtered_front_explain.py`).
