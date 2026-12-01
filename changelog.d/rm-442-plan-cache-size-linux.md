### `$planCacheStats` reports each entry's estimated size on Linux

mongod's `estimatedSizeBytes` is a sum over its C++ objects, so the figure depends on how mongod was built. The Rust MongoDB server gave it on macOS arm64 only and left it out on Linux. A Linux x86_64 build now uses the type layout of mongod's own Linux x86_64 build (libstdc++), measured against mongod 8.2.11: larger strings, sets and deques, and 15 characters held inline in a string instead of 22. On a platform whose mongod has not been measured, the field is still left out.

#### Fixed

- `$planCacheStats` gives each entry mongod's `estimatedSizeBytes` on Linux x86_64 (`LIBSTDCXX_X86_64` in `crates/secantus-commands/src/explain/entry_size.rs`). Fixes RM-442 (tests/backlog/test_rm_340_342_plan_cache_gaps.py::test_an_entry_reports_its_estimated_size_on_linux, tests/backlog/test_rm_340_342_plan_cache_gaps.py::test_entries_of_many_shapes_report_mongods_size_on_linux).
