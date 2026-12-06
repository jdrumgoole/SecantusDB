### A single update or delete that matches nothing tests each document once

An `update` or a `delete` of one document reads its first match before it
writes. When that read ran to its end and matched nothing, the write looked
at every document again, so a filter drawing `$rand` matched three quarters
of the time instead of half, as on mongod 8.2.11.

#### Fixed

- A single-document update or delete whose read matched nothing now takes no
  document, testing each one's filter once as mongod does (upserts still look
  again under the collection lock).
  Fixes RM-855 (tests/backlog/test_rm_found_2026_11_28_single_write_retest.py::test_a_single_update_or_delete_tests_a_miss_once)
