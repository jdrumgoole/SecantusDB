### Reopening a store right after closing it no longer finds it locked

A program that closed an in-process server and opened its data directory again
could be told "Another mongod instance is already running", if it happened to
be starting another process at that moment. The lock on the directory is now
released as the store closes, not when the last copy of the file handle goes.

The Rust MongoDB server's session jobs also follow mongod more closely: the
job that clears out expired sessions forgets those held only in memory, and
the operations both jobs run are counted.

#### Fixed

- `mongod.lock` is unlocked explicitly when the store closes
  (`lockfile.rs::a_copy_in_a_child_process_does_not_keep_it_locked`).
- The transaction reaper forgets an idle session that has no record, even one
  that never wrote a row; `sessionCatalogSize` kept counting it
  (tests/mongod_live/test_logical_sessions.py::test_the_jobs_operations_are_counted).
- `serverStatus.opcounters` and `top` count the session jobs' own operations.
- The collections mongod keeps its own state in, such as
  `config.system.sessions` and `local.system.healthlog`, accept direct writes
  (tests/mongod_live/test_logical_sessions.py::test_direct_writes_to_a_system_collection).
