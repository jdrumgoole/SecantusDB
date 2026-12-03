### A `$natural` hint on a clustered collection keeps the sort its scan returns

The Rust MongoDB server explained a bounded clustered read sorted on `_id`
with a `$natural` hint in the same direction as a `SORT` over the scan;
mongod 8.2.11 plans the `CLUSTERED_IXSCAN` alone. A hint read against the
sort still sorts, as on mongod.

#### Fixed

- Fixes RM-1040 (tests/backlog/test_rm_found_rm915.py::test_a_natural_hint_on_a_bounded_scan_keeps_its_sort)
