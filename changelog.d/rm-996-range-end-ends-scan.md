### Rust MongoDB server: a scan ends where mongod's does at a range's end

An index scan over a range on one field and bounds on the next now ends, as
mongod 8.2's `IndexBoundsChecker` does, at the first key past the later
field's bounds once the earlier field is on the inclusive end of its last
range. It used to seek on and examine one key more, so `keysExamined` in
`explain` read 108 where mongod's reads 107.

#### Fixed

- Fixes RM-996 (tests/backlog/test_rm_found_2026_12_01_rm909.py::test_a_descending_scan_examines_mongods_keys)
