### Rust MongoDB server: the explain of a view's `$near` find is refused

The explain of a `find` on a view whose filter holds `$near` now answers
mongod 8.2's 5626500 (near operators need a sort), as the aggregation the
view's read becomes does, instead of 291.

#### Fixed

Fixes RM-1053 (tests/backlog/test_rm_found_2026_12_01_rm911.py::test_a_near_in_a_views_find_explain_is_refused)
