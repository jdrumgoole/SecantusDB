### zlib block compression on Windows, from mongod's own zlib on every platform

On Windows the Rust MongoDB server refused `block_compressor=zlib` with
`22: Invalid argument`, and would not start on a store holding a zlib
table, because its WiredTiger was built without zlib there. mongod 8.2.11
on Windows makes zlib collections and indexes. WiredTiger's zlib extension
is now built in on every platform, against mongod's own zlib 1.3.2 (mongo
r8.2.11's `src/third_party/zlib`, vendored as `vendor/zlib`, as snappy and
zstd already were). Every build links that copy, so linking no longer
depends on the system's zlib or on `libz-sys`.

#### Fixed

- On Windows, a zlib collection or index is made as mongod makes it, and a
  store holding one moves between `secantusd-mdb` and mongod in both
  directions. Fixes RM-10013
  (tests/backlog/test_rm_windows_zlib.py::test_a_zlib_table_is_made_on_windows,
  ::test_mongod_opens_a_zlib_collection_secantus_wrote,
  ::test_secantus_opens_a_zlib_collection_mongod_wrote).

#### Changed

- `secantus-compressors` compiles mongo's zlib beside its snappy and zstd,
  and its licence is now `BSD-3-Clause AND Zlib`. `secantus-wiredtiger-sys`
  no longer depends on `libz-sys`, and the Linux release binaries no longer
  need `libz.a` or `LIBZ_SYS_STATIC`.
