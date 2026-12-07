### Rust MongoDB server: an SBE plan prints an `$in` list sorted where mongod has sorted it

`explain`'s `slotBasedPlan` now prints an `InList` in the order mongod 8.2
leaves it after canonicalising the filter: sorted beneath an `$or`, and
sorted for two `$in` / `$nin` lists on one path with the same BSON types,
which mongod's boolean simplifier compares (and so sorts) in place. A lone
list keeps the command's order, as on mongod.

#### Fixed

Fixes RM-900 (tests/backlog/test_rm_found_2026_11_30_rm071.py::test_an_in_list_is_printed_in_the_order_canonicalising_left_it)
