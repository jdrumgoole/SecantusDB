### The Rust MongoDB server clears its temp directory at startup

As mongod 8.2 does, `secantusd-mdb` now empties `<dbpath>/_tmp` at startup,
keeping the spill engine's `spilldb`, and writes mongod's `Clearing temp
directory` line (5071100) just before `Dropping spill idents`.

#### Fixed

- A sorter file an earlier run left in `<dbpath>/_tmp` is removed at startup.
- Fixes RM-305 in part (tests/backlog/test_rm_001_028.py::test_startup_clears_the_temp_directory_before_dropping_spill_idents)
