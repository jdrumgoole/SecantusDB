### A direct write of an invalid cluster parameter is refused

The Rust MongoDB server now checks a document written straight to
`config.clusterParameters` before the write commits, as mongod's op
observer does, instead of keeping it and reading its fields leniently.

#### Fixed

- An update leaving a field of the wrong type (14), out of its bounds (2)
  or unknown (40415), and an insert naming no parameter or with a
  non-string `_id` (96), are refused with mongod 8.2.11's messages; the
  write rolls back. A malformed `querySettings` document is still not
  refused (RM-1078, a decision).

Fixes RM-1077 (tests/backlog/test_rm_found_2026_12_01_rm418.py::test_a_direct_write_of_an_invalid_parameter_is_refused)
