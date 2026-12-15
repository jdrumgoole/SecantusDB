### A store moves between Linux, Windows and macOS, and `validate` reads the oplog

A store `secantusd-mdb` writes on one platform now has a test that opens it on
the others. The weekly Windows run writes two stores on each of Linux, Windows
and macOS. One holds every collection and index kind, closed cleanly. The other
holds journaled writes and is then killed. A new job then opens each store on
the other two platforms, under `secantusd-mdb` and under mongod 8.2.11 where
the runner has one. It checks that every document and index walk reads back as
the writer served it and that `validate` is clean. It also checks that a change
stream resumes from the writer's token and that every acknowledged write of the
killed store is there once.

Writing that test found a bug on every platform: `validate` refused
`local.oplog.rs` as a collection that does not exist, although
`listCollections` lists it. It now answers as mongod does. Two neighbouring
answers were also wrong and now match mongod: `{background: true}` on an
unreplicated namespace, and `{metadata: true}`.

#### Added

- `tests/test_store_portability.py` and the `store-portability` job in
  `test.yml`. On the weekly cron and a dispatch, `storage-engine` writes the
  stores on each platform, and the new job opens the other platforms' stores.
- `tests/test_wire_compression_vs_mongod.py`, run on the Windows lane. It
  checks `hello`'s compression negotiation, and a round trip under snappy, zstd
  and zlib, against the mongod beside it. The answers matched mongod 8.2.11 on
  Windows for every offer measured.
- `.github/actions/mongod-windows`: the checksum-pinned mongod.exe 8.2.11,
  shared by the Windows steps that compare against it.

#### Fixed

- `validate` on `local.oplog.rs` answers as mongod 8.2.11 does: `valid`, no
  indexes, its records counted, and under `full` the warning "Skipping
  verification of the WiredTiger table for the oplog.". Before, it answered
  NamespaceNotFound. Fixes RM-10032
  (`tests/backlog/test_rm_validate_unreplicated.py::test_the_oplog_validates_as_mongods`).
- `validate({background: true})` on a namespace mongod does not replicate
  (anything in `local`, and `system.profile`) is refused with mongod's 115
  "... not supported on unreplicated collections" before the collection is
  looked for. Fixes RM-10033
  (`tests/backlog/test_rm_validate_unreplicated.py::test_a_background_validate_of_an_unreplicated_namespace_is_refused`).
- `validate({metadata: true})` checks the catalog only, as mongod does. It
  reports no record counts, every `keysPerIndex` is 0, and each index's `spec`
  is empty. Fixes RM-10034
  (`tests/backlog/test_rm_validate_unreplicated.py::test_a_metadata_validate_reads_no_records`).
- Windows: the suite's stall report includes each xdist worker's thread
  stacks. Windows has no SIGUSR1 and no `ps`, so a worker there dumps its
  stacks when the controller sets a named event, and the controller finds its
  workers from their dump files. `tests/test_crash_stall_watchdog.py` passes
  on Windows and now runs in the Windows lane.
- Windows: four `secantus-storage` integration tests now compile and pass:
  `drop_chunk`, `rename_chunk`, `size_storer` and `tuple_headers`. They
  killed themselves with `kill -9` and read the signal back through
  `std::os::unix`. They now share a helper that uses `TerminateProcess` on
  Windows. The `procstats` unit tests also run on Windows, which has had
  `mem`, `extra_info` and `fs_space` since RM-10004.
