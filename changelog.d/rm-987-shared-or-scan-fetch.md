### Rust MongoDB server: a shared `$or` scan is rechecked in a FETCH of its own

When the branches of an `$or` beside other clauses share one index scan
whose bounds do not decide them, the plan now rechecks the `$or` in a FETCH
of its own under the FETCH of the other clauses, as mongod 8.2.11 does
(`FETCH(b, c) <- FETCH($or) <- IXSCAN a_1`), instead of one FETCH of all.

#### Fixed

- Fixes RM-987 (tests/backlog/test_rm_found_2026_12_01_rm851.py::test_a_shared_inexact_or_scan_has_a_fetch_of_its_own)
